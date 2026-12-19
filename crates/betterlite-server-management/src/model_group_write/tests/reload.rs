use axum::http::StatusCode;
use tracing::Level;

use super::Fixture;
use super::support::{
    ScriptedReload, access_groups, answer, capture_logs, name_check, names, new_request,
    update_request,
};
use crate::model_group_write::create::create_model_group;
use crate::model_group_write::update::update_access_group;

const UNTAGGED: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', NULL, 'seed', 'seed');
"#;

const TWICE_TAGGED: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha", "alpha"]}', 'seed', 'seed');
"#;

#[tokio::test]
async fn snapshot_after_writes() {
    let fixture = Fixture::seeded(UNTAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    create_model_group(
        &new_request("alpha", None, Some(&["d1"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect("the created group");
    let operations = fixture.operations().list();
    assert_eq!(
        operations,
        names(&[
            "deployments_read",
            "deployment_read:d1",
            "deployment_write:d1",
            "snapshot",
            "clear_cache",
        ]),
        "the live snapshot runs after the database write and the reload after the snapshot"
    );
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn reload_zero_changes() {
    let fixture = Fixture::seeded(TWICE_TAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let response = update_access_group(
        "alpha",
        &update_request(None, Some(&["d1"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect("the updated group");
    assert_eq!(
        response.models_updated, 0,
        "the strip wrote but the tag found the group already present"
    );
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployments_read",
            "deployment_write:d1",
            "deployment_read:d1",
            "snapshot",
            "clear_cache",
        ]),
        "the reload runs even when no row was tagged"
    );
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), names(&["alpha"]));
    drop(database);
    fixture.teardown().await;
}

async fn created_row_survives(fixture: &Fixture) {
    let rows = fixture.rows().await;
    assert_eq!(
        access_groups(&rows[0]),
        names(&["alpha"]),
        "the database write survives the verdict"
    );
}

#[tokio::test]
async fn degraded_reload_preserves_writes() {
    let fixture = Fixture::seeded(UNTAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &["d1"], None, Some(&[]));
    let (logs, guard) = capture_logs(Level::INFO);
    let failure = create_model_group(
        &new_request("alpha", None, Some(&["d1"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the degraded reload");
    drop(guard);
    let answer = answer(failure);
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        answer.message,
        "Access group 'alpha' was saved to the database, but model id(s) ['d1'] that this pod was serving are no longer live after the reload it triggered. Other pods reload on their own interval. Check server logs for 'Error upserting deployment' for the cause."
    );
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployment_read:d1",
            "deployment_write:d1",
            "snapshot",
            "clear_cache",
        ])
    );
    created_row_survives(&fixture).await;
    assert!(
        !logs.contents().contains("Successfully created"),
        "the success log waits for the verdict"
    );
    drop(database);
    fixture.teardown().await;
}
