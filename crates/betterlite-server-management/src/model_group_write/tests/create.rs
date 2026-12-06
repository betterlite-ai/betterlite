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

async fn blank_name_refusal(
    fixture: &Fixture,
    database: &RecordingDatabase<'_>,
    reload: &ScriptedReload,
) {
    let blank = create_model_group(
        &new_request("   ", None, Some(&["d2"])),
        Some(database),
        name_check(None),
        reload,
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
}

#[tokio::test]
async fn create_name_whitespace() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    blank_name_refusal(&fixture, &database, &reload).await;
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

async fn both_selection(database: &RecordingDatabase<'_>, reload: &ScriptedReload) {
    let both = create_model_group(
        &new_request("both", Some(&["alpha"]), Some(&["d2"])),
        Some(database),
        name_check(None),
        reload,
    )
    .await
    .expect("the id-selected group");
    assert_eq!(both.model_names, Some(names(&["alpha"])));
    assert_eq!(both.model_ids, Some(names(&["d2"])));
    assert_eq!(both.models_updated, 1);
}

async fn by_name_selection(database: &RecordingDatabase<'_>, reload: &ScriptedReload) {
    let source = NamesSource::with_names(&["alpha", "gamma"]);
    let by_name = create_model_group(
        &new_request("names-only", Some(&["gamma"]), None),
        Some(database),
        name_check(Some(&source)),
        reload,
    )
    .await
    .expect("the name-selected group");
    assert_eq!(by_name.model_ids, None);
    assert_eq!(by_name.models_updated, 1);
}

async fn empty_selection_refusals(database: &RecordingDatabase<'_>, reload: &ScriptedReload) {
    let empty = create_model_group(
        &new_request("empty", Some(&[]), Some(&[])),
        Some(database),
        name_check(None),
        reload,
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
        Some(database),
        name_check(None),
        reload,
    )
    .await
    .expect_err("the empty update selection");
    assert_eq!(answer(update).status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn selection_defaults_and_id_precedence() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    // ids win over names, so no router name check runs even though "alpha" would also be valid
    both_selection(&database, &reload).await;
    by_name_selection(&database, &reload).await;
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), names(&["alpha"]));
    assert_eq!(access_groups(&rows[1]), names(&["both"]));
    assert_eq!(access_groups(&rows[2]), names(&["names-only"]));
    empty_selection_refusals(&database, &reload).await;
    drop(database);
    fixture.teardown().await;
}

async fn missing_name_refusals(
    fixture: &Fixture,
    database: &RecordingDatabase<'_>,
    source: &NamesSource,
    reload: &ScriptedReload,
) {
    let create = create_model_group(
        &new_request("g", Some(&["zeta", "alpha", "zeta"]), None),
        Some(database),
        name_check(Some(source)),
        reload,
    )
    .await
    .expect_err("the missing names");
    assert_eq!(answer(create).message, "Model(s) not found: zeta, zeta");
    let absent = create_model_group(
        &new_request("g", Some(&["zeta", "alpha", "zeta"]), None),
        Some(database),
        name_check(None),
        reload,
    )
    .await
    .expect_err("no router reports every name missing");
    assert_eq!(
        answer(absent).message,
        "Model(s) not found: zeta, alpha, zeta"
    );
    assert!(fixture.operations().list().is_empty());
}

#[tokio::test]
async fn missing_names_in_order() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let partial = NamesSource::with_names(&["alpha"]);
    missing_name_refusals(&fixture, &database, &partial, &reload).await;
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

async fn blank_name_with_database(database: &RecordingDatabase<'_>, reload: &ScriptedReload) {
    let blank_id = create_model_group(
        &new_request("", None, Some(&["d2"])),
        Some(database),
        name_check(None),
        reload,
    )
    .await
    .expect_err("the blank name");
    assert_eq!(
        answer(blank_id).message,
        "access_group is required and cannot be empty"
    );
}

async fn empty_selection_before_database(reload: &ScriptedReload) {
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let empty_selection = create_model_group(
        &new_request("g", Some(&[]), Some(&[])),
        missing_database,
        name_check(None),
        reload,
    )
    .await
    .expect_err("the selection before the database");
    assert_eq!(
        answer(empty_selection).message,
        "Either model_names or model_ids must be provided and non-empty"
    );
}

async fn blank_name_before_database(reload: &ScriptedReload) {
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let blank_name = create_model_group(
        &new_request(" ", Some(&["alpha"]), None),
        missing_database,
        name_check(None),
        reload,
    )
    .await
    .expect_err("the name before the database");
    assert_eq!(
        answer(blank_name).message,
        "access_group is required and cannot be empty"
    );
}

async fn missing_names_before_database(reload: &ScriptedReload) {
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let no_names = NamesSource::with_names(&[]);
    let missing = create_model_group(
        &new_request("g", Some(&["alpha"]), None),
        missing_database,
        name_check(Some(&no_names)),
        reload,
    )
    .await
    .expect_err("the names check before the database");
    assert_eq!(answer(missing).message, "Model(s) not found: alpha");
}

async fn missing_database_answer(reload: &ScriptedReload) {
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let no_database = create_model_group(
        &new_request("g", None, Some(&["d2"])),
        missing_database,
        name_check(None),
        reload,
    )
    .await
    .expect_err("the missing database");
    assert_eq!(
        answer(no_database).message,
        "Database not connected. Cannot create access group."
    );
}

async fn update_database_check_first(reload: &ScriptedReload) {
    let missing_database: Option<&RecordingDatabase<'_>> = None;
    let update = update_access_group(
        "g",
        &update_request(None, None),
        missing_database,
        name_check(None),
        reload,
    )
    .await
    .expect_err("the update database check comes first");
    assert_eq!(answer(update).message, "Database not connected.");
}

async fn update_selection_check(database: &RecordingDatabase<'_>, reload: &ScriptedReload) {
    let update_selection = update_access_group(
        "alpha",
        &update_request(None, None),
        Some(database),
        name_check(None),
        reload,
    )
    .await
    .expect_err("the update selection");
    assert_eq!(
        answer(update_selection).message,
        "Either model_names or model_ids must be provided and non-empty"
    );
}

#[tokio::test]
async fn create_update_validation_precedence() {
    let fixture = Fixture::seeded(SEED).await;
    let database = fixture.database();
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    blank_name_with_database(&database, &reload).await;
    empty_selection_before_database(&reload).await;
    blank_name_before_database(&reload).await;
    missing_names_before_database(&reload).await;
    missing_database_answer(&reload).await;
    update_database_check_first(&reload).await;
    update_selection_check(&database, &reload).await;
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
