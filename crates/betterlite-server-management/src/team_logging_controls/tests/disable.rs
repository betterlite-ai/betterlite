use super::*;

#[tokio::test]
async fn disable_clears_both_slots() {
    let store = fake_store(Some(team("team-1", METADATA)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, _tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let response = run_disable(
        Some(&store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
    assert_eq!(response.status, "success");
    assert_eq!(response.message, "Logging disabled for team team-1");
    assert_eq!(response.data.team_id, "team-1");
    assert!(response.data.success_callbacks.is_empty());
    assert!(response.data.failure_callbacks.is_empty());
    let written = value(&store.written()[0]);
    assert_eq!(
        written.pointer("/logging"),
        Some(&JsonValue::Array(Vec::new()))
    );
    assert_eq!(
        written.pointer("/callback_settings/success_callback"),
        Some(&JsonValue::Array(Vec::new()))
    );
    assert_eq!(
        written.pointer("/callback_settings/failure_callback"),
        Some(&JsonValue::Array(Vec::new()))
    );
}

#[tokio::test]
async fn disable_preserves_other_metadata() {
    let metadata = r#"{"owner": "ops", "legacy_success_callback": ["x"], "callback_settings": {"success_callback": ["langsmith"], "callbacks": ["datadog"], "callback_vars": {"langfuse_host": "https://lf.example"}}}"#;
    let store = fake_store(Some(team("team-1", metadata)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, _tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    run_disable(
        Some(&store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
    let written = value(&store.written()[0]);
    assert_eq!(written.pointer("/owner"), Some(&value(r#""ops""#)));
    assert_eq!(
        written.pointer("/legacy_success_callback"),
        Some(&value(r#"["x"]"#))
    );
    assert_eq!(
        written.pointer("/callback_settings/callbacks"),
        Some(&value(r#"["datadog"]"#))
    );
    assert_eq!(
        written.pointer("/callback_settings/callback_vars/langfuse_host"),
        Some(&value(r#""https://lf.example""#))
    );
}

#[tokio::test]
async fn encrypt_before_store() {
    let metadata = r#"{"callback_settings": {"callback_vars": {"langfuse_secret_key": "sk-1", "langfuse_host": "https://lf.example"}}}"#;
    let store = fake_store(Some(team("team-1", metadata)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, _tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    run_disable(
        Some(&store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
    let stored = store.written()[0].clone();
    assert!(stored.contains("litellm_enc::"));
    assert!(!stored.contains("sk-1"));
    let written = value(&stored);
    assert_eq!(
        written.pointer("/callback_settings/callback_vars/langfuse_host"),
        Some(&value(r#""https://lf.example""#))
    );
    let sealed = r#"{"callback_settings": {"callback_vars": {"langfuse_secret_key": "litellm_enc::SEALED"}}}"#;
    let second = fake_store(Some(team("team-1", sealed)));
    run_disable(
        Some(&second),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
    assert_eq!(
        value(&second.written()[0]).pointer("/callback_settings/callback_vars/langfuse_secret_key"),
        Some(&value(r#""litellm_enc::SEALED""#))
    );
}

#[tokio::test]
async fn cipher_failure_matches_dependency() {
    let metadata = r#"{"callback_settings": {"success_callback": ["langsmith"], "callback_vars": {"langfuse_secret_key": "sk-1"}}}"#;
    let store = fake_store(Some(team("team-1", metadata)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, _tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let broken = broken_cipher();
    run_disable(
        Some(&store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &broken,
    )
    .await
    .unwrap();
    let expected_plain = json(
        r#"{"callback_settings": {"success_callback": [], "failure_callback": [], "callbacks": [], "callback_vars": {"langfuse_secret_key": "sk-1"}}, "logging": []}"#,
    );
    let expected = serde_json::from_value::<JsonValue>(transform_callback_vars(
        &serde_json::to_value(&expected_plain).unwrap(),
        &Transform::Encrypt(&broken),
    ))
    .unwrap();
    let written = value(&store.written()[0]);
    assert_eq!(written, expected);
    assert_eq!(
        written.pointer("/callback_settings/callback_vars/langfuse_secret_key"),
        Some(&value(r#""sk-1""#))
    );
}
