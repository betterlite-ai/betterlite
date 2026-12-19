use super::*;

#[tokio::test]
async fn get_slash_team_id() {
    let metadata = r#"{"logging": [{"callback_name": "langfuse", "callback_type": "success", "callback_vars": {}}]}"#;
    let store = fake_store(Some(team("org/team-a", metadata)));
    let access = team_access(false);
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let response = run_read(Some(&store), &access, &caller, "org/team-a", &cipher)
        .await
        .unwrap();
    assert_eq!(response.data.team_id, "org/team-a");
    assert_eq!(response.data.success_callbacks, vec!["langfuse".to_owned()]);
}

#[tokio::test]
async fn list_masked_secrets() {
    let metadata = r#"{"logging": [{"callback_name": "langfuse", "callback_vars": {"langfuse_host": "https://lf.example", "langfuse_secret_key": "sk-1"}}]}"#;
    let store = fake_store(Some(team("team-1", metadata)));
    let access = team_access(false);
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let response = run_read(Some(&store), &access, &caller, "team-1", &cipher)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&response.data.callback_vars).unwrap(),
        value(
            r#"{"langfuse_host": "https://lf.example", "langfuse_secret_key": "***REDACTED***"}"#
        )
    );
    assert_eq!(response.data.success_callbacks, vec!["langfuse".to_owned()]);
    assert_eq!(response.data.failure_callbacks, vec!["langfuse".to_owned()]);
}

#[tokio::test]
async fn logging_shadows_legacy() {
    let metadata = r#"{"logging": [{"callback_name": "langfuse", "callback_type": "success", "callback_vars": {"langfuse_host": "https://lf.example"}}], "callback_settings": {"success_callback": ["langsmith"], "callback_vars": {"langsmith_api_key": "ls-1"}}}"#;
    let store = fake_store(Some(team("team-1", metadata)));
    let access = team_access(false);
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let response = run_read(Some(&store), &access, &caller, "team-1", &cipher)
        .await
        .unwrap();
    assert_eq!(response.data.success_callbacks, vec!["langfuse".to_owned()]);
    assert!(response.data.failure_callbacks.is_empty());
    assert_eq!(
        serde_json::to_value(&response.data.callback_vars).unwrap(),
        value(r#"{"langfuse_host": "https://lf.example"}"#)
    );
}
