use axum::http::StatusCode;
use tracing::Level;

use super::Fixture;
use super::database::RecordingDatabase;
use super::support::{
    NamesSource, RecordingCache, ScriptedReload, answer, capture_logs, escaped, name_check, names,
    new_request, update_request,
};
use crate::model_group_write::create::create_model_group;
use crate::model_group_write::delete::delete_access_group;
use crate::model_group_write::update::update_access_group;

const TAGGED: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed');
"#;

const UNREADABLE: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed'),
           ('d2', 'beta', '{}', '["not-a-mapping"]', 'seed', 'seed');
"#;

#[tokio::test]
async fn existence_exception_mapping() {
    let fixture = Fixture::seeded(TAGGED).await;
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let (logs, guard) = capture_logs(Level::ERROR);
    fixture.fail_next_all_read("existence read failed");
    let update = update_access_group(
        "alpha",
        &update_request(None, Some(&["d1"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the failing existence read");
    let update_refusal = answer(update);
    assert_eq!(update_refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        update_refusal.message,
        "Failed to check access group existence: existence read failed"
    );
    fixture.fail_next_all_read("existence read failed");
    let delete = delete_access_group("alpha", Some(&database), &cache, &reload)
        .await
        .expect_err("the failing existence read");
    let delete_refusal = answer(delete);
    assert_eq!(
        delete_refusal.message,
        "Failed to check access group existence: existence read failed"
    );
    assert_eq!(
        fixture.operations().list(),
        names(&["deployments_read", "deployments_read"]),
        "each handler ran only its failing existence read"
    );
    assert!(
        !logs.contents().contains("Error updating access group"),
        "the existence block has no error log of its own"
    );
    assert!(!logs.contents().contains("Error deleting access group"));
    drop(guard);
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn operation_exception_mapping() {
    let create_fixture = Fixture::seeded(UNREADABLE).await;
    let create_database = create_fixture.database();
    let create_reload = ScriptedReload::new(create_fixture.operations(), &[], None, None);
    let (create_logs, create_guard) = capture_logs(Level::ERROR);
    let create = create_model_group(
        &new_request("new-group", None, Some(&["d1"])),
        Some(&create_database),
        name_check(None),
        &create_reload,
    )
    .await
    .expect_err("the unreadable discovery row");
    drop(create_guard);
    let create_refusal = answer(create);
    assert_eq!(create_refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        create_refusal.message,
        "Failed to create access group: model_info for deployment d2 is not a JSON object"
    );
    assert!(create_logs.contents().contains(
        "Error creating access group 'new-group': model_info for deployment d2 is not a JSON object"
    ));

    let update_fixture = Fixture::seeded(TAGGED).await;
    let update_database = update_fixture.database();
    let update_reload = ScriptedReload::new(update_fixture.operations(), &[], None, None);
    update_fixture.fail_next_write("write failed");
    let (update_logs, update_guard) = capture_logs(Level::ERROR);
    let update = update_access_group(
        "alpha",
        &update_request(None, Some(&["d1"])),
        Some(&update_database),
        name_check(None),
        &update_reload,
    )
    .await
    .expect_err("the failing strip write");
    drop(update_guard);
    let update_refusal = answer(update);
    assert_eq!(update_refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        update_refusal.message,
        "Failed to update access group: write failed"
    );
    assert!(
        update_logs
            .contents()
            .contains("Error updating access group 'alpha': write failed")
    );

    let mut delete_fixture = Fixture::seeded(UNREADABLE).await;
    delete_fixture.hide("d2");
    let delete_database = delete_fixture.database();
    let delete_cache = RecordingCache::new(delete_fixture.operations());
    let delete_reload = ScriptedReload::new(delete_fixture.operations(), &[], None, None);
    let (delete_logs, delete_guard) = capture_logs(Level::ERROR);
    let delete = delete_access_group(
        "alpha",
        Some(&delete_database),
        &delete_cache,
        &delete_reload,
    )
    .await
    .expect_err("the unreadable strip row");
    drop(delete_guard);
    let delete_refusal = answer(delete);
    assert_eq!(delete_refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        delete_refusal.message,
        "Failed to delete access group: model_info for deployment d2 is not a readable JSON object; refusing to rewrite it"
    );
    assert!(
        delete_logs
            .contents()
            .contains("Error deleting access group 'alpha': model_info for deployment d2 is not a readable JSON object; refusing to rewrite it")
    );
    drop(create_database);
    drop(update_database);
    drop(delete_database);
    create_fixture.teardown().await;
    update_fixture.teardown().await;
    delete_fixture.teardown().await;
}

#[tokio::test]
async fn pre_try_failures_escape() {
    let fixture = Fixture::seeded(TAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let source = NamesSource::failing("router read failed");
    let (logs, guard) = capture_logs(Level::ERROR);
    let create = create_model_group(
        &new_request("g", Some(&["alpha"]), None),
        Some(&database),
        name_check(Some(&source)),
        &reload,
    )
    .await
    .expect_err("the failing router read");
    assert_eq!(escaped(create), "router read failed");
    let no_database_target: Option<&RecordingDatabase<'_>> = None;
    let no_database = create_model_group(
        &new_request("g", Some(&["alpha"]), None),
        no_database_target,
        name_check(Some(&source)),
        &reload,
    )
    .await
    .expect_err("the names check precedes the database check");
    assert_eq!(escaped(no_database), "router read failed");
    let blank = create_model_group(
        &new_request("", Some(&["alpha"]), None),
        Some(&database),
        name_check(Some(&source)),
        &reload,
    )
    .await
    .expect_err("the blank name precedes the names check");
    assert_eq!(
        answer(blank).message,
        "access_group is required and cannot be empty"
    );
    let update = update_access_group(
        "alpha",
        &update_request(Some(&["beta"]), None),
        Some(&database),
        name_check(Some(&source)),
        &reload,
    )
    .await
    .expect_err("the failing router read");
    assert_eq!(escaped(update), "router read failed");
    assert_eq!(
        fixture.operations().list(),
        names(&["deployments_read"]),
        "the update's existence read ran before the names check escaped"
    );
    assert!(
        !logs.contents().contains("Error creating access group"),
        "an escape outside the operation try is not wrapped or logged"
    );
    assert!(!logs.contents().contains("Error updating access group"));
    drop(guard);
    drop(database);
    fixture.teardown().await;
}
