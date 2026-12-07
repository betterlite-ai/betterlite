use axum::http::StatusCode;
use tracing::Level;

use super::Fixture;
use super::support::{
    NamesSource, ScriptedReload, access_groups, answer, capture_logs, name_check, names,
    tagged_info, update_request,
};
use crate::model_group_write::types::NewModelGroupResponse;
use crate::model_group_write::update::{merge_pairs, update_access_group};

const SEED: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed'),
           ('d2', 'beta', '{}', NULL, 'seed', 'seed'),
           ('d3', 'gamma', '{}', NULL, 'seed', 'seed');
"#;

const TWO_TAGGED: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed'),
           ('d2', 'beta', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed'),
           ('d3', 'gamma', '{}', NULL, 'seed', 'seed');
"#;

const UNREADABLE: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed'),
           ('d2', 'beta', '{}', '["not-a-mapping"]', 'seed', 'seed'),
           ('d3', 'gamma', '{}', NULL, 'seed', 'seed');
"#;

async fn assert_updated_group(fixture: &Fixture, response: &NewModelGroupResponse) {
    assert_eq!(response.access_group, "alpha");
    assert_eq!(response.model_names, Some(names(&["beta"])));
    assert_eq!(response.models_updated, 1);
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), Vec::<String>::new());
    assert_eq!(access_groups(&rows[1]), names(&["alpha"]));
    assert_eq!(access_groups(&rows[2]), Vec::<String>::new());
}

fn merged_pairs_replace_in_place() {
    let first = tagged_info("first");
    let second = tagged_info("second");
    let old = tagged_info("old");
    let merged = merge_pairs(
        &[
            ("d1".to_owned(), first.clone()),
            ("d3".to_owned(), old.clone()),
        ],
        &[
            ("d1".to_owned(), second.clone()),
            ("d2".to_owned(), first.clone()),
        ],
    );
    assert_eq!(
        merged,
        vec![
            ("d1".to_owned(), second),
            ("d3".to_owned(), old),
            ("d2".to_owned(), first),
        ],
        "an updated pair replaces its stripped pair in place and a new one appends"
    );
}

#[tokio::test]
async fn update_missing_before_model_validation() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let failure = update_access_group(
        "absent",
        &update_request(Some(&["missing"]), None),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the absent group");
    let answer = answer(failure);
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.message, "Access group 'absent' not found");
    assert_eq!(
        fixture.operations().list(),
        names(&["deployments_read"]),
        "the existence check runs before the names check and writes nothing"
    );
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn update_strip_then_tag() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let source = NamesSource::with_names(&["alpha", "beta", "gamma"]);
    let (logs, guard) = capture_logs(Level::DEBUG);
    let response = update_access_group(
        "alpha",
        &update_request(Some(&["beta"]), None),
        Some(&database),
        name_check(Some(&source)),
        &reload,
    )
    .await
    .expect("the updated group");
    drop(guard);
    assert!(
        logs.contents()
            .contains("Updating access group: alpha with models:"),
        "the handler logs the group name and the requested models"
    );
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployments_read",
            "deployment_write:d1",
            "deployments_read_names:beta",
            "deployment_write:d2",
            "snapshot",
            "clear_cache",
        ])
    );
    assert_updated_group(&fixture, &response).await;
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn update_count_excludes_removals() {
    let fixture = Fixture::seeded(TWO_TAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let response = update_access_group(
        "alpha",
        &update_request(None, Some(&["d3"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect("the updated group");
    assert_eq!(response.models_updated, 1, "two strips do not count");
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployments_read",
            "deployment_write:d1",
            "deployment_write:d2",
            "deployment_read:d3",
            "deployment_write:d3",
            "snapshot",
            "clear_cache",
        ])
    );
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), Vec::<String>::new());
    assert_eq!(access_groups(&rows[1]), Vec::<String>::new());
    assert_eq!(access_groups(&rows[2]), names(&["alpha"]));
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn unreadable_unrelated_row() {
    let mut fixture = Fixture::seeded(UNREADABLE).await;
    fixture.hide("d2");
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let failure = update_access_group(
        "alpha",
        &update_request(None, Some(&["d3"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the unreadable row stops the strip loop");
    let answer = answer(failure);
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        answer.message,
        "Failed to update access group: model_info for deployment d2 is not a readable JSON object; refusing to rewrite it"
    );
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployments_read",
            "deployment_write:d1"
        ]),
        "the strip of the first row commits before the unreadable one fails"
    );
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), Vec::<String>::new());
    assert_eq!(access_groups(&rows[2]), Vec::<String>::new());
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn update_verdict_pair_merge() {
    merged_pairs_replace_in_place();
    let fixture = Fixture::seeded(TWO_TAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &["d1", "d2", "d3"], None, Some(&[]));
    let (logs, guard) = capture_logs(Level::INFO);
    let failure = update_access_group(
        "alpha",
        &update_request(None, Some(&["d3"])),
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
        "Access group 'alpha' was saved to the database, but model id(s) ['d1', 'd2', 'd3'] that this pod was serving are no longer live after the reload it triggered. Other pods reload on their own interval. Check server logs for 'Error upserting deployment' for the cause."
    );
    assert!(
        !logs.contents().contains("Successfully updated"),
        "the success log waits for the verdict"
    );
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[2]), names(&["alpha"]));
    drop(database);
    fixture.teardown().await;
}
