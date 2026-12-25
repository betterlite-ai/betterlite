#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::model_effective_fields::error::ModelFieldError;
use crate::model_write_fields::access::ModelWriteAccess;
use crate::team_model_cleanup::deployments::DeploymentRow;

use super::super::add::{add_model_to_db, add_team_model_to_db, setup_team_model_assignment};
use super::super::error::ModelTeamAssignmentError;
use super::super::existing::update_existing_assignment;
use super::super::team_update::{get_public_model_name, update_team_model_in_db};
use super::super::types::{
    ModelWriter, StoredDeployment, TeamAssignment, TeamUpdateContext, UpdateDeployment,
};
use super::support::{
    FakeCache, FakeDeployments, FakeModelTable, FakeStore, FakeTeamRows, MergeSources as Merge,
    access, cipher, deployment_row, failing_cipher, number, object, plain_user, proxy_admin,
    stored, text,
};

fn team_deployment(model_name: &str, team_id: &str) -> JsonObject {
    let mut deployment = plain_deployment(model_name);
    if let Some(Json::Object(info)) = deployment.get_mut("model_info") {
        info.insert("team_id".to_owned(), text(team_id));
    }
    deployment
}

fn plain_deployment(model_name: &str) -> JsonObject {
    object(vec![
        ("model_name", text(model_name)),
        (
            "litellm_params",
            Json::Object(object(vec![("model", text("m"))])),
        ),
        (
            "model_info",
            Json::Object(object(vec![("id", text("model-1"))])),
        ),
    ])
}

#[tokio::test]
async fn a_supplied_slot_takes_the_row() {
    let table = FakeModelTable::default();
    let slot = FakeModelTable::default();
    let cipher = cipher();
    let writer = ModelWriter {
        table: &table,
        slot: Some(&slot),
        cipher: &cipher,
        new_master_key: None,
        actor: Some("user-1"),
    };
    let row = add_model_to_db(&plain_deployment("gpt-4o"), &writer)
        .await
        .expect("the row is created");
    assert_eq!(row.model_name, "gpt-4o");
    assert_eq!(slot.created().len(), 1);
    assert!(table.created().is_empty());
}

#[tokio::test]
async fn the_table_takes_the_row_without_a_slot() {
    let table = FakeModelTable::default();
    let cipher = cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: Some("user-1"),
    };
    let row = add_model_to_db(&plain_deployment("gpt-4o"), &writer)
        .await
        .expect("the row is created");
    assert_eq!(row.model_name, "gpt-4o");
    assert_eq!(table.created().len(), 1);
}

#[tokio::test]
async fn an_encryption_failure_stops_the_insert() {
    let table = FakeModelTable::default();
    let cipher = failing_cipher();
    let mut deployment = plain_deployment("gpt-4o");
    deployment.insert(
        "litellm_params".to_owned(),
        Json::Object(object(vec![("api_key", text("sk-new"))])),
    );
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    let error = add_model_to_db(&deployment, &writer)
        .await
        .expect_err("the secret cannot be sealed");
    assert!(matches!(error, ModelTeamAssignmentError::Secrets(_)));
    assert!(table.created().is_empty());
}

#[tokio::test]
async fn a_deployment_without_a_team_id_creates_nothing() {
    let table = FakeModelTable::default();
    let store = FakeStore::absent("team-1");
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let cipher = cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    let teams = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    let deployment = object(vec![
        ("model_name", text("gpt-4o")),
        (
            "litellm_params",
            Json::Object(object(vec![("model", text("m"))])),
        ),
        (
            "model_info",
            Json::Object(object(vec![("id", text("model-1"))])),
        ),
    ]);
    let row = add_team_model_to_db(&deployment, &writer, &teams)
        .await
        .expect("the deployment is judged");
    assert!(row.is_none());
    assert!(table.created().is_empty());
}

#[tokio::test]
async fn a_team_deployment_registers_its_public_name() {
    let table = FakeModelTable::default();
    let store = FakeStore::present("team-1", Some(vec![]));
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let cipher = cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    let teams = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    let row = add_team_model_to_db(&team_deployment("gpt-4o", "team-1"), &writer, &teams)
        .await
        .expect("the deployment is created")
        .expect("a team deployment returns its row");
    assert!(row.model_name.starts_with("model_name_team-1_"));
    assert_eq!(
        row.model_info.get("team_public_model_name"),
        Some(&text("gpt-4o"))
    );
    assert_eq!(store.appended(), vec![vec![String::from("gpt-4o")]]);
    assert_eq!(table.created().len(), 1);
    let seen = cache.seen().expect("the team grant refreshes the cache");
    assert_eq!(seen.team_id, "team-1");
    assert_eq!(
        seen.models,
        vec![String::from("all-proxy-models"), String::from("gpt-4o")]
    );
}

#[tokio::test]
async fn an_empty_public_name_creates_the_row_without_a_grant() {
    let table = FakeModelTable::default();
    let store = FakeStore::present("team-1", Some(vec![]));
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let cipher = cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    let teams = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    let row = add_team_model_to_db(&team_deployment("", "team-1"), &writer, &teams)
        .await
        .expect("the deployment is created")
        .expect("a team deployment returns its row");
    assert!(row.model_name.starts_with("model_name_team-1_"));
    assert!(!row.model_info.contains_key("team_public_model_name"));
    assert!(store.appended().is_empty());
}

#[tokio::test]
async fn a_missing_team_row_fails_after_the_row_write() {
    let table = FakeModelTable::default();
    let store = FakeStore::absent("team-1");
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let cipher = cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    let teams = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    let error = add_team_model_to_db(&team_deployment("gpt-4o", "team-1"), &writer, &teams)
        .await
        .expect_err("the grant cannot be written");
    assert!(matches!(error, ModelTeamAssignmentError::TeamModels(_)));
    assert_eq!(table.created().len(), 1);
}

#[tokio::test]
async fn a_row_write_failure_writes_no_grant() {
    let table = FakeModelTable::failing();
    let store = FakeStore::present("team-1", Some(vec![]));
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let cipher = cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    let teams = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    let error = add_team_model_to_db(&team_deployment("gpt-4o", "team-1"), &writer, &teams)
        .await
        .expect_err("the row write fails before the grant");
    assert!(matches!(error, ModelTeamAssignmentError::Failure { .. }));
    assert!(store.appended().is_empty());
}

#[tokio::test]
async fn a_failed_grant_write_keeps_the_row() {
    let table = FakeModelTable::default();
    let store = FakeStore::failing_write("team-1", Some(vec![]));
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let cipher = cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    let teams = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    let error = add_team_model_to_db(&team_deployment("gpt-4o", "team-1"), &writer, &teams)
        .await
        .expect_err("the grant write fails");
    assert!(matches!(error, ModelTeamAssignmentError::TeamModels(_)));
    assert_eq!(table.created().len(), 1);
}

#[tokio::test]
async fn setup_writes_the_public_grant() {
    let store = FakeStore::present("team-1", Some(vec![]));
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let teams = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    setup_team_model_assignment("team-1", "public", &teams)
        .await
        .expect("the grant is written");
    assert_eq!(store.appended(), vec![vec![String::from("public")]]);
}

#[tokio::test]
async fn setup_without_a_store_is_refused() {
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let teams: TeamAssignment<'_, FakeStore> = TeamAssignment {
        store: None,
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    let error = setup_team_model_assignment("team-1", "public", &teams)
        .await
        .expect_err("a grant needs a database");
    assert!(matches!(error, ModelTeamAssignmentError::TeamModels(_)));
}

fn db_model_with_team() -> StoredDeployment {
    stored(
        "model-1",
        "model_name_team-a_old",
        object(vec![("model", text("m"))]),
        object(vec![
            ("team_id", text("team-a")),
            ("team_public_model_name", text("public-a")),
        ]),
    )
}

#[tokio::test]
async fn a_new_team_gets_an_internal_name() {
    let table = FakeModelTable::default();
    let store = FakeStore::present("team-b", Some(vec![]));
    let rows = FakeTeamRows::with_team("team-b");
    let deployments = FakeDeployments::of(vec![]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let merge = Merge::new();
    let db_model = db_model_with_team();
    let patch = UpdateDeployment {
        model_name: None,
        litellm_params: None,
        model_info: Some(object(vec![("team_id", text("team-b"))])),
        blocked: None,
    };
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    let write_access = ModelWriteAccess {
        teams: &rows,
        team_access: &team_access,
    };
    let context = TeamUpdateContext {
        writer: &table,
        model_write: &write_access,
    };
    let row = update_team_model_in_db(&db_model, &patch, &merge.sources(), &teams, &context)
        .await
        .expect("the move updates the row");
    assert!(row.model_name.starts_with("model_name_team-b_"));
    let updates = table.updates();
    assert_eq!(updates.len(), 1);
    assert!(updates[0].1.model_name.starts_with("model_name_team-b_"));
    assert_eq!(store.appended(), vec![vec![String::from("public-a")]]);
}

#[tokio::test]
async fn the_same_team_keeps_its_internal_name() {
    let table = FakeModelTable::default();
    let store = FakeStore::present("team-a", Some(vec![String::from("public-a")]));
    let rows = FakeTeamRows::with_team("team-a");
    let deployments = FakeDeployments::of(vec![]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let merge = Merge::new();
    let db_model = db_model_with_team();
    let patch = UpdateDeployment {
        model_name: Some(String::from("claimed")),
        litellm_params: None,
        model_info: Some(object(vec![("team_id", text("team-a"))])),
        blocked: None,
    };
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    let write_access = ModelWriteAccess {
        teams: &rows,
        team_access: &team_access,
    };
    let context = TeamUpdateContext {
        writer: &table,
        model_write: &write_access,
    };
    let row = update_team_model_in_db(&db_model, &patch, &merge.sources(), &teams, &context)
        .await
        .expect("the rename updates the row");
    assert_eq!(row.model_name, "model_name_team-a_old");
    assert_eq!(table.updates()[0].1.model_name, "model_name_team-a_old");
    assert_eq!(store.models(), Some(vec![String::from("claimed")]));
}

#[tokio::test]
async fn authorization_runs_before_any_write() {
    let table = FakeModelTable::default();
    let store = FakeStore::present("team-a", Some(vec![]));
    let rows = FakeTeamRows::with_team("team-a");
    let deployments = FakeDeployments::of(vec![]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = plain_user();
    let merge = Merge::new();
    let db_model = db_model_with_team();
    let patch = UpdateDeployment {
        model_name: None,
        litellm_params: None,
        model_info: Some(object(vec![("team_id", text("team-x"))])),
        blocked: None,
    };
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    let write_access = ModelWriteAccess {
        teams: &rows,
        team_access: &team_access,
    };
    let context = TeamUpdateContext {
        writer: &table,
        model_write: &write_access,
    };
    let error = update_team_model_in_db(&db_model, &patch, &merge.sources(), &teams, &context)
        .await
        .expect_err("the missing team is refused");
    assert!(matches!(error, ModelTeamAssignmentError::Write(_)));
    assert!(table.updates().is_empty());
}

#[tokio::test]
async fn ptu_validation_runs_before_the_write() {
    let table = FakeModelTable::default();
    let store = FakeStore::present("team-a", Some(vec![]));
    let rows = FakeTeamRows::with_team("team-a");
    let deployments = FakeDeployments::of(vec![]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let merge = Merge::new();
    let db_model = stored(
        "model-1",
        "model_name_team-a_old",
        object(vec![("model", text("m"))]),
        object(vec![("team_id", text("team-a"))]),
    );
    let patch = UpdateDeployment {
        model_name: None,
        litellm_params: None,
        model_info: Some(object(vec![
            ("team_id", text("team-a")),
            ("ptu_count", number(3)),
        ])),
        blocked: None,
    };
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    let write_access = ModelWriteAccess {
        teams: &rows,
        team_access: &team_access,
    };
    let context = TeamUpdateContext {
        writer: &table,
        model_write: &write_access,
    };
    let error = update_team_model_in_db(&db_model, &patch, &merge.sources(), &teams, &context)
        .await
        .expect_err("the unpaired count is refused");
    assert!(matches!(
        error,
        ModelTeamAssignmentError::Fields(ModelFieldError::PtuInvalid { .. })
    ));
    assert!(table.updates().is_empty());
}

#[tokio::test]
async fn no_patch_team_merges_only() {
    let table = FakeModelTable::default();
    let store = FakeStore::present("team-a", Some(vec![]));
    let rows = FakeTeamRows::with_team("team-a");
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let merge = Merge::new();
    let db_model = stored("model-1", "legacy-name", object(vec![]), object(vec![]));
    let patch = UpdateDeployment {
        model_name: Some(String::from("renamed")),
        litellm_params: None,
        model_info: None,
        blocked: None,
    };
    let deployments = FakeDeployments::of(vec![]);
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    let write_access = ModelWriteAccess {
        teams: &rows,
        team_access: &team_access,
    };
    let context = TeamUpdateContext {
        writer: &table,
        model_write: &write_access,
    };
    let row = update_team_model_in_db(&db_model, &patch, &merge.sources(), &teams, &context)
        .await
        .expect("the patch merges");
    assert_eq!(row.model_name, "renamed");
    assert!(store.appended().is_empty());
}

fn public_name_patch(model_name: &str, team_id: Option<&str>) -> UpdateDeployment {
    UpdateDeployment {
        model_name: Some(model_name.to_owned()),
        litellm_params: None,
        model_info: team_id.map(|id| object(vec![("team_id", text(id))])),
        blocked: None,
    }
}

#[test]
fn a_real_rename_wins() {
    let db_model = stored(
        "model-1",
        "legacy-name",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("public-old")),
        ]),
    );
    assert_eq!(
        get_public_model_name(&public_name_patch("renamed", Some("team-1")), &db_model),
        "renamed"
    );
}

#[test]
fn an_internal_echo_keeps_the_stored_public_name() {
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("public-old")),
        ]),
    );
    assert_eq!(
        get_public_model_name(
            &public_name_patch("model_name_team-1_echo", Some("team-1")),
            &db_model
        ),
        "public-old"
    );
    assert_eq!(
        get_public_model_name(
            &public_name_patch("model_name_team-1_echo", None),
            &db_model
        ),
        "public-old"
    );
}

#[test]
fn an_echo_of_the_db_name_keeps_the_stored_public_name() {
    let db_model = stored(
        "model-1",
        "legacy-name",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("public-old")),
        ]),
    );
    assert_eq!(
        get_public_model_name(&public_name_patch("legacy-name", Some("team-1")), &db_model),
        "public-old"
    );
}

#[test]
fn an_empty_patch_team_falls_back_to_the_db_team() {
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("public-old")),
        ]),
    );
    assert_eq!(
        get_public_model_name(
            &public_name_patch("model_name_team-1_echo", Some("")),
            &db_model
        ),
        "public-old"
    );
}

#[test]
fn empty_names_fall_through_to_the_db_name() {
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("")),
        ]),
    );
    assert_eq!(
        get_public_model_name(&public_name_patch("", None), &db_model),
        "model_name_team-1_old"
    );
}

fn team_world<'world>(
    store: &'world FakeStore,
    deployments: &'world FakeDeployments,
    cache: &'world FakeCache,
    team_access: &'world TeamAccess,
    caller: &'world TeamCaller,
) -> TeamAssignment<'world, FakeStore> {
    TeamAssignment {
        store: Some(store),
        deployments: Some(deployments),
        access: Some(team_access),
        cache,
        caller,
    }
}

#[tokio::test]
async fn a_missing_old_public_name_adds_the_new_one() {
    let store = FakeStore::present("team-1", Some(vec![]));
    let deployments = FakeDeployments::of(vec![]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("")),
        ]),
    );
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    update_existing_assignment("team-1", "public-new", &db_model, &teams)
        .await
        .expect("the grant is added");
    assert_eq!(store.appended(), vec![vec![String::from("public-new")]]);
    assert_eq!(
        store.writes.lock().expect("the writes open").len(),
        1,
        "an empty stored name is not a rename from it"
    );
}

#[tokio::test]
async fn an_unchanged_name_does_nothing() {
    let store = FakeStore::present("team-1", Some(vec![String::from("public")]));
    let deployments = FakeDeployments::of(vec![]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![("team_public_model_name", text("public"))]),
    );
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    update_existing_assignment("team-1", "public", &db_model, &teams)
        .await
        .expect("the unchanged name is a no-op");
    assert!(store.appended().is_empty());
    assert_eq!(store.models(), Some(vec![String::from("public")]));
}

#[tokio::test]
async fn an_empty_new_public_name_adds_nothing() {
    let store = FakeStore::present("team-1", Some(vec![]));
    let deployments = FakeDeployments::of(vec![]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![("team_public_model_name", text(""))]),
    );
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    update_existing_assignment("team-1", "", &db_model, &teams)
        .await
        .expect("an empty public name is not a grant");
    assert!(store.appended().is_empty());
    assert!(store.writes.lock().expect("the writes open").is_empty());
}

fn public_row(model_name: &str, public: &str) -> DeploymentRow {
    deployment_row(
        model_name,
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text(public)),
        ]),
    )
}

#[tokio::test]
async fn a_sibling_keeps_the_old_grant() {
    let store = FakeStore::present("team-1", Some(vec![String::from("public")]));
    let deployments = FakeDeployments::of(vec![public_row("model_name_team-1_other", "public")]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("public")),
        ]),
    );
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    update_existing_assignment("team-1", "renamed", &db_model, &teams)
        .await
        .expect("the new grant is added");
    assert_eq!(
        store.models(),
        Some(vec![String::from("public"), String::from("renamed")])
    );
}

#[tokio::test]
async fn a_lone_rename_retires_the_old_grant() {
    let store = FakeStore::present("team-1", Some(vec![String::from("public")]));
    let deployments = FakeDeployments::of(vec![public_row("model_name_team-1_other", "other")]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("public")),
        ]),
    );
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    update_existing_assignment("team-1", "renamed", &db_model, &teams)
        .await
        .expect("the old grant is retired");
    assert_eq!(store.models(), Some(vec![String::from("renamed")]));
}

#[tokio::test]
async fn a_missing_db_handle_skips_the_rename() {
    let store = FakeStore::present("team-1", Some(vec![String::from("public")]));
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("public")),
        ]),
    );
    let teams = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    update_existing_assignment("team-1", "renamed", &db_model, &teams)
        .await
        .expect("the warning path is not an error");
    assert!(store.appended().is_empty());
    assert_eq!(store.models(), Some(vec![String::from("public")]));
}

#[tokio::test]
async fn a_failed_delete_keeps_the_added_grant() {
    let store = FakeStore::failing_second_write("team-1", Some(vec![String::from("public")]));
    let deployments = FakeDeployments::of(vec![]);
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("team_public_model_name", text("public")),
        ]),
    );
    let teams = team_world(&store, &deployments, &cache, &team_access, &caller);
    let error = update_existing_assignment("team-1", "renamed", &db_model, &teams)
        .await
        .expect_err("the delete fails");
    assert!(matches!(error, ModelTeamAssignmentError::TeamModels(_)));
    assert_eq!(
        store.models(),
        Some(vec![String::from("public"), String::from("renamed")])
    );
}
