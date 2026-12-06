use rstest::rstest;

use super::*;

#[tokio::test]
async fn get_and_disable_no_db() {
    let access = team_access(false);
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let read_error = run_read(None, &access, &caller, "team-1", &cipher)
        .await
        .unwrap_err();
    assert_eq!(read_error.failure(), no_db_failure());
    let disable_error = run_disable(
        &disable_deps(None, &access, &cache, &audit),
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(disable_error.failure(), no_db_failure());
    assert!(cache.teams().is_empty());
    assert!(tasks.take().is_empty());
}

#[tokio::test]
async fn get_missing_team_admin_404() {
    let store = fake_store(None);
    let access = team_access(false);
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let error = run_read(Some(&store), &access, &caller, "team-9", &cipher)
        .await
        .unwrap_err();
    assert_eq!(
        error.failure(),
        error_failure(StatusCode::NOT_FOUND, "Team id = team-9 does not exist.")
    );
}

#[rstest]
#[case::internal_user(Some(UserRole::InternalUser))]
#[case::no_role(None)]
#[tokio::test]
async fn get_missing_team_other_403(#[case] role: Option<UserRole>) {
    let store = fake_store(None);
    let access = team_access(false);
    let caller = caller(role, Some("u2"));
    let cipher = cipher();
    let error = run_read(Some(&store), &access, &caller, "team-9", &cipher)
        .await
        .unwrap_err();
    assert_eq!(error.failure(), denied_failure());
}

#[rstest]
#[case::proxy_admin(Some(UserRole::ProxyAdmin))]
#[case::internal_user(Some(UserRole::InternalUser))]
#[case::no_role(None)]
#[tokio::test]
async fn disable_missing_team_404(#[case] role: Option<UserRole>) {
    let store = fake_store(None);
    let access = team_access(false);
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let cipher = cipher();
    let caller = caller(role, Some("u2"));
    let error = run_disable(
        &disable_deps(Some(&store), &access, &cache, &audit),
        &caller,
        None,
        "team-9",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.failure(),
        error_failure(StatusCode::NOT_FOUND, "Team id = team-9 does not exist.")
    );
    assert!(cache.teams().is_empty());
    assert!(tasks.take().is_empty());
}

#[tokio::test]
async fn scoped_admin_allowed() {
    let store = fake_store(Some(team("team-1", METADATA)));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, _tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let cipher = cipher();
    let roster_admin = caller(Some(UserRole::InternalUser), Some("u1"));
    run_disable(
        &disable_deps(Some(&store), &team_access(false), &cache, &audit),
        &roster_admin,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
    assert_eq!(store.written().len(), 1);
    let org_admin = caller(Some(UserRole::InternalUser), Some("u2"));
    run_disable(
        &disable_deps(Some(&store), &team_access(true), &cache, &audit),
        &org_admin,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
    assert_eq!(store.written().len(), 2);
    run_read(
        Some(&store),
        &team_access(true),
        &org_admin,
        "team-1",
        &cipher,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn unrelated_caller_denied() {
    let store = fake_store(Some(team("team-1", METADATA)));
    let access = team_access(false);
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::InternalUser), Some("u2"));
    let cipher = cipher();
    let read_error = run_read(Some(&store), &access, &caller, "team-1", &cipher)
        .await
        .unwrap_err();
    assert_eq!(read_error.failure(), denied_failure());
    let disable_error = run_disable(
        &disable_deps(Some(&store), &access, &cache, &audit),
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(disable_error.failure(), denied_failure());
    assert!(store.written().is_empty());
    assert!(cache.teams().is_empty());
    assert!(tasks.take().is_empty());
}
