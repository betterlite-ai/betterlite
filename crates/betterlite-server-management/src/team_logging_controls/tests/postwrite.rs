use super::*;

// LiteLLM reads team.metadata.get and fails on a null row; betterlite starts from {}
#[tokio::test]
async fn null_metadata_starts_from_empty_object() {
    let store = fake_store(Some(team("team-1", "null")));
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
    let written = value(&store.written()[0]);
    assert_eq!(written.pointer("/logging"), Some(&value("[]")));
    assert_eq!(
        written.pointer("/callback_settings/success_callback"),
        Some(&value("[]"))
    );
    assert_eq!(
        written.pointer("/callback_settings/callbacks"),
        Some(&value("[]"))
    );
    assert_eq!(
        written.pointer("/callback_settings/callback_vars"),
        Some(&value("{}"))
    );
    assert_eq!(cache.teams().len(), 1);
}

#[tokio::test]
async fn object_permission_retained() {
    let store = fake_store(Some(team("team-1", METADATA)));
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
    let cached = cache.teams();
    assert_eq!(cached.len(), 1);
    assert_eq!(
        cached[0]
            .team
            .fields
            .object_permission
            .as_ref()
            .map(|permission| permission.object_permission_id.as_str()),
        Some("op-1")
    );
    assert!(cached[0].last_refreshed_at.is_none());
}

#[tokio::test]
async fn null_update_404() {
    let mut store = fake_store(Some(team("team-1", METADATA)));
    store.update_missing = true;
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let error = run_disable(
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
    .unwrap_err();
    assert_eq!(
        error.failure(),
        error_failure(
            StatusCode::NOT_FOUND,
            "Team id = team-1 does not exist. Error updating team logging"
        )
    );
    assert!(cache.teams().is_empty());
    assert!(tasks.take().is_empty());
}

#[tokio::test]
async fn refresh_then_audit() {
    let store = fake_store(Some(team("team-1", METADATA)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, tasks) = audit_recording(&events, Arc::new(RecordingWriter::default()));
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
    assert_eq!(
        *events.lock().unwrap_or_else(PoisonError::into_inner),
        vec![String::from("refresh:team-1"), String::from("audit")]
    );
    assert_eq!(tasks.take().len(), 1);
}
