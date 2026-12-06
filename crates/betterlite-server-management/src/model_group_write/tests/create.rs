use axum::http::StatusCode;
use tracing::Level;

use super::Fixture;
use super::database::RecordingDatabase;
use super::support::{
    NamesSource, ScriptedReload, access_groups, answer, capture_logs, name_check, names,
    new_request, update_request,
};
use crate::model_group_write::create::create_model_group;
use crate::model_group_write::update::update_access_group;

const SEED: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed'),
           ('d2', 'beta', '{}', NULL, 'seed', 'seed'),
           ('d3', 'gamma', '{}', NULL, 'seed', 'seed');
"#;

const UNTAGGED: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', NULL, 'seed', 'seed'),
           ('d2', 'beta', '{}', NULL, 'seed', 'seed');
"#;

#[tokio::test]
async fn blank_name_is_refused_before_any_read() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let blank = create_model_group(
        &new_request("   ", None, Some(&["d2"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the blank name");
    let failure = answer(blank);
    assert_eq!(failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        failure.message,
        "access_group is required and cannot be empty"
    );
    assert!(fixture.operations().list().is_empty());
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn the_requested_name_is_kept_and_logged() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let (logs, guard) = capture_logs(Level::DEBUG);
    let kept = create_model_group(
        &new_request(" kept ", None, Some(&["d2"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect("the created group");
    drop(guard);
    assert!(
        logs.contents().contains("Creating access group:  kept "),
        "the handler logs the requested name and models"
    );
    assert_eq!(kept.access_group, " kept ");
    assert_eq!(kept.model_names, None);
    assert_eq!(kept.model_ids, Some(names(&["d2"])));
    assert_eq!(kept.models_updated, 1);
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[1]), names(&[" kept "]));
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployment_read:d2",
            "deployment_write:d2",
            "snapshot",
            "clear_cache",
        ])
    );
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn ids_win_over_names() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    // ids win over names, so no router name check runs even though "alpha" would also be valid
    let both = create_model_group(
        &new_request("both", Some(&["alpha"]), Some(&["d2"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect("the id-selected group");
    assert_eq!(both.model_names, Some(names(&["alpha"])));
    assert_eq!(both.model_ids, Some(names(&["d2"])));
    assert_eq!(both.models_updated, 1);
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), names(&["alpha"]));
    assert_eq!(access_groups(&rows[1]), names(&["both"]));
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn names_select_through_the_router() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let source = NamesSource::with_names(&["alpha", "gamma"]);
    let by_name = create_model_group(
        &new_request("names-only", Some(&["gamma"]), None),
        Some(&database),
        name_check(Some(&source)),
        &reload,
    )
    .await
    .expect("the name-selected group");
    assert_eq!(by_name.model_ids, None);
    assert_eq!(by_name.models_updated, 1);
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[2]), names(&["names-only"]));
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn empty_selection_is_refused() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let empty = create_model_group(
        &new_request("empty", Some(&[]), Some(&[])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the empty selection");
    assert_eq!(
        answer(empty).message,
        "Either model_names or model_ids must be provided and non-empty"
    );
    let update = update_access_group(
        "alpha",
        &update_request(Some(&[]), Some(&[])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the empty update selection");
    assert_eq!(answer(update).status, StatusCode::BAD_REQUEST);
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn missing_names_keep_request_order() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let partial = NamesSource::with_names(&["alpha"]);
    let create = create_model_group(
        &new_request("g", Some(&["zeta", "alpha", "zeta"]), None),
        Some(&database),
        name_check(Some(&partial)),
        &reload,
    )
    .await
    .expect_err("the missing names");
    assert_eq!(answer(create).message, "Model(s) not found: zeta, zeta");
    let absent = create_model_group(
        &new_request("g", Some(&["zeta", "alpha", "zeta"]), None),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("no router reports every name missing");
    assert_eq!(
        answer(absent).message,
        "Model(s) not found: zeta, alpha, zeta"
    );
    assert!(fixture.operations().list().is_empty());
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn update_checks_existence_before_names() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let partial = NamesSource::with_names(&["alpha"]);
    let update = update_access_group(
        "alpha",
        &update_request(Some(&["zeta", "alpha", "zeta"]), None),
        Some(&database),
        name_check(Some(&partial)),
        &reload,
    )
    .await
    .expect_err("the missing update names");
    assert_eq!(answer(update).message, "Model(s) not found: zeta, zeta");
    assert_eq!(
        fixture.operations().list(),
        names(&["deployments_read"]),
        "the update read the group map for the existence check and then stopped"
    );
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn blank_name_with_a_database_is_refused() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let blank_id = create_model_group(
        &new_request("", None, Some(&["d2"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the blank name");
    assert_eq!(
        answer(blank_id).message,
        "access_group is required and cannot be empty"
    );
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn empty_selection_answers_before_the_database() {
    let fixture = Fixture::seeded(SEED).await;
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let empty_selection = create_model_group(
        &new_request("g", Some(&[]), Some(&[])),
        missing_database,
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the selection before the database");
    assert_eq!(
        answer(empty_selection).message,
        "Either model_names or model_ids must be provided and non-empty"
    );
    fixture.teardown().await;
}

#[tokio::test]
async fn blank_name_answers_before_the_database() {
    let fixture = Fixture::seeded(SEED).await;
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let blank_name = create_model_group(
        &new_request(" ", Some(&["alpha"]), None),
        missing_database,
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the name before the database");
    assert_eq!(
        answer(blank_name).message,
        "access_group is required and cannot be empty"
    );
    fixture.teardown().await;
}

#[tokio::test]
async fn missing_names_answer_before_the_database() {
    let fixture = Fixture::seeded(SEED).await;
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let no_names = NamesSource::with_names(&[]);
    let missing = create_model_group(
        &new_request("g", Some(&["alpha"]), None),
        missing_database,
        name_check(Some(&no_names)),
        &reload,
    )
    .await
    .expect_err("the names check before the database");
    assert_eq!(answer(missing).message, "Model(s) not found: alpha");
    fixture.teardown().await;
}

#[tokio::test]
async fn missing_database_answers_not_connected() {
    let fixture = Fixture::seeded(SEED).await;
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let no_database = create_model_group(
        &new_request("g", None, Some(&["d2"])),
        missing_database,
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the missing database");
    assert_eq!(
        answer(no_database).message,
        "Database not connected. Cannot create access group."
    );
    fixture.teardown().await;
}

#[tokio::test]
async fn update_checks_the_database_first() {
    let fixture = Fixture::seeded(SEED).await;
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let update = update_access_group(
        "g",
        &update_request(None, None),
        missing_database,
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the update database check comes first");
    assert_eq!(answer(update).message, "Database not connected.");
    fixture.teardown().await;
}

#[tokio::test]
async fn update_refuses_an_empty_selection() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let update_selection = update_access_group(
        "alpha",
        &update_request(None, None),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the update selection");
    assert_eq!(
        answer(update_selection).message,
        "Either model_names or model_ids must be provided and non-empty"
    );
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn duplicate_exact_name() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let duplicate = create_model_group(
        &new_request("alpha", None, Some(&["d2"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the exact duplicate");
    let failure = answer(duplicate);
    assert_eq!(failure.status, StatusCode::CONFLICT);
    assert_eq!(
        failure.message,
        "Access group 'alpha' already exists. Use PUT /access_group/alpha/update to modify it."
    );
    assert_eq!(fixture.operations().list(), names(&["deployments_read"]));
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[1]), Vec::<String>::new());
    let other_case = create_model_group(
        &new_request("Alpha", None, Some(&["d2"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect("the differently cased group");
    assert_eq!(other_case.models_updated, 1);
    let retagged = fixture.rows().await;
    assert_eq!(access_groups(&retagged[1]), names(&["Alpha"]));
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn partial_tag_failure() {
    let fixture = Fixture::seeded(UNTAGGED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let failure = create_model_group(
        &new_request("grp", None, Some(&["d1", "missing", "d2"])),
        Some(&database),
        name_check(None),
        &reload,
    )
    .await
    .expect_err("the missing id");
    let answer = answer(failure);
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer.message,
        "Deployment with model_id 'missing' not found in Database."
    );
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployment_read:d1",
            "deployment_write:d1",
            "deployment_read:missing",
        ])
    );
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), names(&["grp"]));
    assert_eq!(access_groups(&rows[1]), Vec::<String>::new());
    drop(database);
    fixture.teardown().await;
}
