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
async fn update_existence_refusal_maps_to_a_500() {
    let fixture = Fixture::seeded(TAGGED).await;
    let database = fixture.database();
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
    drop(guard);
    let refusal = answer(update);
    assert_eq!(refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        refusal.message,
        "Failed to check access group existence: existence read failed"
    );
    assert_eq!(
        fixture.operations().list(),
        names(&["deployments_read"]),
        "the handler ran only its failing existence read"
    );
    assert!(
        !logs.contents().contains("Error updating access group"),
        "the existence block has no error log of its own"
    );
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn delete_existence_refusal_maps_to_a_500() {
    let fixture = Fixture::seeded(TAGGED).await;
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let (logs, guard) = capture_logs(Level::ERROR);
    fixture.fail_next_all_read("existence read failed");
    let delete = delete_access_group("alpha", Some(&database), &cache, &reload)
        .await
        .expect_err("the failing existence read");
    drop(guard);
    assert_eq!(
        answer(delete).message,
        "Failed to check access group existence: existence read failed"
    );
    assert_eq!(
        fixture.operations().list(),
        names(&["deployments_read"]),
        "the handler ran only its failing existence read"
    );
    assert!(!logs.contents().contains("Error deleting access group"));
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn create_wraps_an_unreadable_row_as_a_500() {
    let fixture = Fixture::seeded(UNREADABLE).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let (logs, guard) = capture_logs(Level::ERROR);
    let create = create_model_group(
        &new_request("new-group", None, Some(&["d1"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the unreadable discovery row");
    drop(guard);
    let refusal = answer(create);
    assert_eq!(refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        refusal.message,
        "Failed to create access group: model_info for deployment d2 is not a JSON object"
    );
    assert!(logs.contents().contains(
        "Error creating access group 'new-group': model_info for deployment d2 is not a JSON object"
    ));
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn update_wraps_a_write_failure_as_a_500() {
    let fixture = Fixture::seeded(TAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    fixture.fail_next_write("write failed");
    let (logs, guard) = capture_logs(Level::ERROR);
    let update = update_access_group(
        "alpha",
        &update_request(None, Some(&["d1"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the failing strip write");
    drop(guard);
    let refusal = answer(update);
    assert_eq!(refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        refusal.message,
        "Failed to update access group: write failed"
    );
    assert!(
        logs.contents()
            .contains("Error updating access group 'alpha': write failed")
    );
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn delete_wraps_an_unreadable_row_as_a_500() {
    let mut fixture = Fixture::seeded(UNREADABLE).await;
    fixture.hide("d2");
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let (logs, guard) = capture_logs(Level::ERROR);
    let delete = delete_access_group("alpha", Some(&database), &cache, &reload)
        .await
        .expect_err("the unreadable strip row");
    drop(guard);
    let refusal = answer(delete);
    assert_eq!(refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        refusal.message,
        "Failed to delete access group: model_info for deployment d2 is not a readable JSON object; refusing to rewrite it"
    );
    assert!(
        logs.contents()
            .contains("Error deleting access group 'alpha': model_info for deployment d2 is not a readable JSON object; refusing to rewrite it")
    );
    drop(database);
    fixture.teardown().await;
}

#[test]
fn existence_exception_mapping() {
    update_existence_refusal_maps_to_a_500();
    delete_existence_refusal_maps_to_a_500();
}

#[test]
fn operation_exception_mapping() {
    create_wraps_an_unreadable_row_as_a_500();
    update_wraps_a_write_failure_as_a_500();
    delete_wraps_an_unreadable_row_as_a_500();
}

async fn router_failures_escape_before_try(
    database: &RecordingDatabase<'_>,
    source: &NamesSource,
    reload: &ScriptedReload,
) {
    let create = create_model_group(
        &new_request("g", Some(&["alpha"]), None),
        Some(database),
        name_check(Some(source)),
        reload,
    )
    .await
    .expect_err("the failing router read");
    assert_eq!(escaped(create), "router read failed");
    let no_database_target: Option<&RecordingDatabase<'_>> = None;
    let no_database = create_model_group(
        &new_request("g", Some(&["alpha"]), None),
        no_database_target,
        name_check(Some(source)),
        reload,
    )
    .await
    .expect_err("the names check precedes the database check");
    assert_eq!(escaped(no_database), "router read failed");
    let blank = create_model_group(
        &new_request("", Some(&["alpha"]), None),
        Some(database),
        name_check(Some(source)),
        reload,
    )
    .await
    .expect_err("the blank name precedes the names check");
    assert_eq!(
        answer(blank).message,
        "access_group is required and cannot be empty"
    );
}

async fn update_failure_escapes_after_existence(
    database: &RecordingDatabase<'_>,
    source: &NamesSource,
    reload: &ScriptedReload,
) {
    let update = update_access_group(
        "alpha",
        &update_request(Some(&["beta"]), None),
        Some(database),
        name_check(Some(source)),
        reload,
    )
    .await
    .expect_err("the failing router read");
    assert_eq!(escaped(update), "router read failed");
}

#[tokio::test]
async fn pre_try_failures_escape() {
    let fixture = Fixture::seeded(TAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let source = NamesSource::failing("router read failed");
    let (logs, guard) = capture_logs(Level::ERROR);
    router_failures_escape_before_try(&database, &source, &reload).await;
    update_failure_escapes_after_existence(&database, &source, &reload).await;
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
