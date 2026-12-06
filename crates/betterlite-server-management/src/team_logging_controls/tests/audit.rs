use futures_util::future::join_all;

use super::*;

#[tokio::test]
async fn changed_by_audit() {
    let store = fake_store(Some(team("team-1", METADATA)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let writer = Arc::new(RecordingWriter::default());
    let writer_port: Arc<dyn TeamAuditWriter> = Arc::<RecordingWriter>::clone(&writer);
    let (audit, tasks) = audit_with_writer(writer_port);
    let cipher = cipher();
    run_changes(&store, &cache, &audit, &cipher).await;
    join_all(tasks.take()).await;
    let rows = writer.rows();
    assert_eq!(rows.len(), 3);
    assert_first_row(&rows[0]);
    assert_eq!(rows[1].changed_by.as_deref(), Some("u1"));
    assert_eq!(rows[2].changed_by.as_deref(), Some("default_user_id"));
}

async fn run_changes(
    store: &FakeStore,
    cache: &RecordingCache,
    audit: &TeamCallbackAudit,
    cipher: &DbCipher,
) {
    let header = caller(Some(UserRole::ProxyAdmin), Some("u1"));
    run_disable(
        &disable_deps(Some(store), &team_access(false), cache, audit),
        &header,
        Some("ops-bot"),
        "team-1",
        cipher,
    )
    .await
    .unwrap();
    let empty_header = caller(Some(UserRole::ProxyAdmin), Some("u1"));
    run_disable(
        &disable_deps(Some(store), &team_access(false), cache, audit),
        &empty_header,
        Some(""),
        "team-1",
        cipher,
    )
    .await
    .unwrap();
    let nobody = caller(Some(UserRole::ProxyAdmin), None);
    run_disable(
        &disable_deps(Some(store), &team_access(false), cache, audit),
        &nobody,
        None,
        "team-1",
        cipher,
    )
    .await
    .unwrap();
}

fn assert_first_row(row: &AuditLogRecord) {
    assert_eq!(row.id, AUDIT_ID);
    assert_eq!(row.updated_at.to_rfc3339(), NOW);
    assert_eq!(row.changed_by.as_deref(), Some("ops-bot"));
    assert_eq!(
        row.changed_by_api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("hashed-key"))
    );
    assert_eq!(
        (row.action, row.table_name, row.object_id.as_str()),
        (AuditAction::Updated, AuditTable::Team, "team-1")
    );
    let before = value(
        r#"{"metadata": {"owner": "ops", "logging": [{"callback_name": "langsmith", "callback_vars": {"langsmith_api_key": "***REDACTED***"}}], "callback_settings": {"success_callback": ["langsmith"], "failure_callback": ["datadog"], "callbacks": [], "callback_vars": {"langfuse_secret_key": "***REDACTED***"}}}}"#,
    );
    let after = value(
        r#"{"metadata": {"owner": "ops", "logging": [], "callback_settings": {"success_callback": [], "failure_callback": [], "callbacks": [], "callback_vars": {"langfuse_secret_key": "***REDACTED***"}}}}"#,
    );
    assert_eq!(row.before_value.as_ref(), Some(&before));
    assert_eq!(row.updated_values.as_ref(), Some(&after));
}

#[tokio::test]
async fn postwrite_failure_keeps_row() {
    let store = fake_store(Some(team("team-1", METADATA)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let failing_cache = RecordingCache::failing(Arc::clone(&events));
    let (audit, tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let response = run_disable(
        &disable_deps(Some(&store), &team_access(false), &failing_cache, &audit),
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
    assert_eq!(response.status, "success");
    assert_eq!(store.written().len(), 1);
    join_all(tasks.take()).await;
    let second = fake_store(Some(team("team-1", METADATA)));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (failing_audit, failing_tasks) = audit_with_writer(Arc::new(FailingWriter));
    let second_response = run_disable(
        &disable_deps(Some(&second), &team_access(false), &cache, &failing_audit),
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
    assert_eq!(second_response.status, "success");
    assert_eq!(second.written().len(), 1);
    join_all(failing_tasks.take()).await;
}
