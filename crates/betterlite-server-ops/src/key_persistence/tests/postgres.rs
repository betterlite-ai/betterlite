use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use chrono::{DateTime, NaiveDateTime, Utc};
use rust_decimal::Decimal;

use betterlite_server_management::access_group_sync::fixtures::{
    KeyCall, ScriptedCache, ScriptedKeyDatabase,
};
use betterlite_server_management::access_group_sync::key::KeyMembershipStatement;
use betterlite_server_management::key_access::error::DetailShape;

use super::super::Row;
use super::super::error::{GenerationFailure, KeyPersistenceError};
use super::super::fixtures::database::{SeedKey, SeedUser, TestDatabase};
use super::super::generation::{Prepared, generate_key_helper_fn};
use super::super::input::{GenerateKeyInput, QueryType, RequestType, TableName};
use super::super::persist::write_rows;
use super::super::saved_token::SavedTokenError;
use super::support::{
    CountingNonces, Ports, cipher, empty_input, fixture, instant, json, map, object, settings,
    strings, text,
};

const TOKEN: &str = "sk-1234567890abcdef";

fn field<'row>(row: &'row BTreeMap<String, JsonData>, name: &str) -> &'row JsonData {
    row.get(name).unwrap_or_else(|| panic!("{name} is stored"))
}

fn stored_text(row: &BTreeMap<String, JsonData>, name: &str) -> String {
    match field(row, name) {
        JsonData::String(value) => value.clone(),
        other @ (JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Null
        | JsonData::Array(_)
        | JsonData::Object(_)) => panic!("{name} is text, found {other:?}"),
    }
}

fn returned_text(row: &Row, name: &str) -> String {
    match row.get(name) {
        Some(JsonData::String(value)) => value.clone(),
        other => panic!("{name} is text, found {other:?}"),
    }
}

fn naive_utc(value: &str) -> DateTime<Utc> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
        .expect("a naive timestamp")
        .and_utc()
}

#[tokio::test]
async fn saved_token_validation_before_writes() {
    let database = TestDatabase::start().await.expect("the test database");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let input = GenerateKeyInput {
        token: Some("sk-saved".to_owned()),
        user_id: Some("saved-user".to_owned()),
        ..empty_input()
    };
    let mut user_data = Row::new();
    user_data.insert("user_id".to_owned(), text("saved-user"));
    user_data.insert("spend".to_owned(), json("0"));
    let mut key_data = Row::new();
    key_data.insert("token".to_owned(), text("sk-saved"));
    key_data.insert("aliases".to_owned(), text("not json"));
    key_data.insert("config".to_owned(), text("{}"));
    key_data.insert("metadata".to_owned(), text("null"));
    key_data.insert("permissions".to_owned(), text("{}"));
    key_data.insert("model_max_budget".to_owned(), text("{}"));
    key_data.insert("router_settings".to_owned(), text("{}"));
    key_data.insert("expires".to_owned(), JsonData::Null);
    let prepared = Prepared {
        token: "sk-saved".to_owned(),
        user_data,
        key_data,
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let error = write_rows(database.store(), &state, &input, prepared)
        .await
        .expect_err("the saved aliases do not decode");
    assert!(matches!(
        &error,
        KeyPersistenceError::Raised(failure)
            if matches!(
                failure.as_ref(),
                GenerationFailure::SavedToken(SavedTokenError::Json {
                    field: "aliases",
                    ..
                })
            )
    ));
    assert_eq!(error.response(), (Some(500_u16), Some(DetailShape::Error)));
    assert_eq!(
        database.user_row("saved-user").await.expect("the row read"),
        None
    );
    assert_eq!(
        database.key_count("sk-saved").await.expect("the row read"),
        0
    );
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn user_insert_model_inheritance() {
    let database = TestDatabase::start().await.expect("the test database");
    database
        .seed_user(SeedUser {
            user_id: "u1",
            user_alias: Some("seed"),
            spend: 4.0_f64,
            models: &["m1", "m2"],
        })
        .await
        .expect("the seed");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let inherited = GenerateKeyInput {
        token: Some("sk-inherit".to_owned()),
        user_id: Some("u1".to_owned()),
        ..empty_input()
    };
    let own = GenerateKeyInput {
        token: Some("sk-own".to_owned()),
        user_id: Some("u1".to_owned()),
        models: vec!["own".to_owned()],
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let row = generate_key_helper_fn(&state, &inherited, &cipher, &random)
        .await
        .expect("the inherited key");
    assert_eq!(row.get("models"), Some(&strings(&["m1", "m2"])));
    let row = generate_key_helper_fn(&state, &own, &cipher, &random)
        .await
        .expect("the own models");
    assert_eq!(row.get("models"), Some(&strings(&["own"])));

    let stored = database
        .key_row("sk-inherit")
        .await
        .expect("the row read")
        .expect("the inherited row");
    assert_eq!(field(&stored, "models"), &strings(&["m1", "m2"]));
    let stored = database
        .key_row("sk-own")
        .await
        .expect("the row read")
        .expect("the own row");
    assert_eq!(field(&stored, "models"), &strings(&["own"]));
    let user = database
        .user_row("u1")
        .await
        .expect("the row read")
        .expect("the seeded user");
    assert_eq!(field(&user, "user_alias"), &text("seed"));
    assert_eq!(field(&user, "spend"), &json("4"));
    assert_eq!(field(&user, "models"), &strings(&["m1", "m2"]));
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn user_only_return() {
    let database = TestDatabase::start().await.expect("the test database");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        request_type: RequestType::User,
        table_name: Some(TableName::User),
        token: Some("sk-user-only".to_owned()),
        user_id: Some("u-only".to_owned()),
        user_alias: Some("only".to_owned()),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let row = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect("the user row");
    assert!(!row.contains_key("token"));
    assert!(!row.contains_key("key_alias"));
    assert!(!row.contains_key("token_id"));
    assert_eq!(row.get("user_id"), Some(&text("u-only")));
    assert_eq!(row.get("user_alias"), Some(&text("only")));
    assert_eq!(row.get("budget_reset_at"), Some(&JsonData::Null));

    let stored = database
        .user_row("u-only")
        .await
        .expect("the row read")
        .expect("the inserted user");
    assert_eq!(field(&stored, "user_alias"), &text("only"));
    assert_eq!(
        database
            .key_count("sk-user-only")
            .await
            .expect("the row read"),
        0
    );
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn user_update_map() {
    let database = TestDatabase::start().await.expect("the test database");
    database
        .seed_user(SeedUser {
            user_id: "update-me",
            user_alias: Some("old"),
            spend: 7.0_f64,
            models: &["seed-model"],
        })
        .await
        .expect("the seed");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        token: Some("sk-update".to_owned()),
        user_id: Some("update-me".to_owned()),
        query_type: QueryType::UpdateData,
        update_key_values: Some(BTreeMap::from([
            ("user_alias".to_owned(), text("renamed")),
            ("max_parallel_requests".to_owned(), json("3")),
        ])),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let row = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect("the updated key");
    assert_eq!(row.get("models"), Some(&JsonData::Array(Vec::new())));

    let user = database
        .user_row("update-me")
        .await
        .expect("the row read")
        .expect("the updated user");
    assert_eq!(field(&user, "user_alias"), &text("renamed"));
    assert_eq!(field(&user, "max_parallel_requests"), &json("3"));
    assert_eq!(field(&user, "spend"), &json("7"));
    assert_eq!(field(&user, "models"), &strings(&["seed-model"]));
    let stored = database
        .key_row("sk-update")
        .await
        .expect("the row read")
        .expect("the key row");
    assert_eq!(field(&stored, "models"), &JsonData::Array(Vec::new()));
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn key_group_sync_order_and_original_ids() {
    let database = TestDatabase::start().await.expect("the test database");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::from([
        ("g1".to_owned(), Vec::new()),
        ("g2".to_owned(), Vec::new()),
    ]));
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        token: Some("sk-groups".to_owned()),
        user_id: Some("group-user".to_owned()),
        access_group_ids: Some(vec!["g2".to_owned(), "g1".to_owned()]),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let row = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect("the grouped key");
    let hashed = hash_token("sk-groups");
    assert_eq!(row.get("token_id"), Some(&text(&hashed)));
    assert_eq!(row.get("token"), Some(&text("sk-groups")));
    let calls = membership.calls.lock().expect("calls").clone();
    assert_eq!(
        calls,
        vec![KeyCall::Move {
            statement: KeyMembershipStatement::Attach,
            key_token: hashed.clone(),
            access_group_ids: vec!["g1".to_owned(), "g2".to_owned()],
        }]
    );
    let cached = cache.calls.lock().expect("calls").clone();
    assert_eq!(cached, vec!["g1".to_owned(), "g2".to_owned()]);

    let stored = database
        .key_row("sk-groups")
        .await
        .expect("the row read")
        .expect("the key row");
    assert_eq!(field(&stored, "access_group_ids"), &strings(&["g2", "g1"]));
    assert_eq!(field(&stored, "token"), &text(&hashed));
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn response_hash_relation_timestamps() {
    let database = TestDatabase::start().await.expect("the test database");
    database
        .seed_budget("budget-1", 100.0_f64)
        .await
        .expect("the seed");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        token: Some("sk-relation".to_owned()),
        user_id: Some("relation-user".to_owned()),
        budget_id: Some("budget-1".to_owned()),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let row = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect("the related key");
    let hashed = hash_token("sk-relation");
    assert_eq!(row.get("token_id"), Some(&text(&hashed)));
    assert_eq!(row.get("token"), Some(&text("sk-relation")));
    assert_eq!(row.get("budget_id"), Some(&text("budget-1")));
    let budget = database
        .budget_row("budget-1")
        .await
        .expect("the row read")
        .expect("the seeded budget");
    assert_eq!(
        row.get("litellm_budget_table"),
        Some(&JsonData::Object(budget))
    );
    let created = returned_text(&row, "created_at");
    let updated = returned_text(&row, "updated_at");
    assert_eq!(created, updated);
    let stored = database
        .key_row("sk-relation")
        .await
        .expect("the row read")
        .expect("the key row");
    assert_eq!(field(&stored, "budget_id"), &text("budget-1"));
    assert_eq!(field(&stored, "token"), &text(&hashed));
    assert_eq!(
        instant(&created),
        naive_utc(&stored_text(&stored, "created_at"))
    );
    assert_eq!(
        instant(&updated),
        naive_utc(&stored_text(&stored, "updated_at"))
    );

    let one_time = GenerateKeyInput {
        token: Some("sk-no-relation".to_owned()),
        user_id: Some("relation-user".to_owned()),
        ..empty_input()
    };
    let row = generate_key_helper_fn(&state, &one_time, &cipher, &random)
        .await
        .expect("the one-time key");
    assert_eq!(row.get("budget_id"), Some(&JsonData::Null));
    assert_eq!(row.get("litellm_budget_table"), Some(&JsonData::Null));
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn http_exception_passthrough_and_other_500() {
    let database = TestDatabase::start().await.expect("the test database");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let missing_organization = GenerateKeyInput {
        token: Some("sk-org-http".to_owned()),
        user_id: Some("org-user".to_owned()),
        organization_id: Some("missing-org".to_owned()),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let error = generate_key_helper_fn(&state, &missing_organization, &cipher, &random)
        .await
        .expect_err("the organization does not exist");
    assert!(matches!(
        error,
        KeyPersistenceError::Http { status: 400, .. }
    ));
    assert_eq!(error.response(), (Some(400_u16), Some(DetailShape::Error)));
    assert!(error.to_string().contains("Organization ID=missing-org"));
    assert_eq!(
        database.user_row("org-user").await.expect("the row read"),
        None
    );
    assert_eq!(
        database
            .key_count("sk-org-http")
            .await
            .expect("the row read"),
        0
    );

    let rejected = GenerateKeyInput {
        token: Some("sk-other-500".to_owned()),
        user_id: Some("reject-user".to_owned()),
        ..empty_input()
    };
    let error = generate_key_helper_fn(&state, &rejected, &cipher, &random)
        .await
        .expect_err("the deliberate user check");
    assert!(matches!(error, KeyPersistenceError::Raised(_)));
    assert_eq!(error.to_string(), "Internal Server Error.");
    assert_eq!(error.response(), (Some(500_u16), Some(DetailShape::Error)));
    assert_eq!(
        database
            .user_row("reject-user")
            .await
            .expect("the row read"),
        None
    );
    assert_eq!(
        database
            .key_count("sk-other-500")
            .await
            .expect("the row read"),
        0
    );
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn native_get_spend_routes_without_license() {
    let database = TestDatabase::start().await.expect("the test database");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        token: Some("sk-spend-routes".to_owned()),
        user_id: Some("spend-user".to_owned()),
        permissions: map(json(r#"{"get_spend_routes": true}"#)),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let row = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect("the spend routes permission");
    assert_eq!(
        row.get("permissions"),
        Some(&json(r#"{"get_spend_routes":true}"#))
    );
    let stored = database
        .key_row("sk-spend-routes")
        .await
        .expect("the row read")
        .expect("the key row");
    assert_eq!(
        field(&stored, "permissions"),
        &json(r#"{"get_spend_routes":true}"#)
    );
    database.close().await.expect("the database closes");
}

pub(super) async fn pinned_rows() {
    let database = TestDatabase::start().await.expect("the test database");
    database
        .seed_budget("budget-1", 100.0_f64)
        .await
        .expect("the seed");
    database
        .seed_budget("org-budget", 50.0_f64)
        .await
        .expect("the seed");
    database
        .seed_organization("org-1", "org-budget")
        .await
        .expect("the seed");
    database.seed_permission("op-1").await.expect("the seed");
    database
        .seed_user(SeedUser {
            user_id: "pinned-user",
            user_alias: Some("seed"),
            spend: 9.0_f64,
            models: &["seed-model"],
        })
        .await
        .expect("the seed");
    database
        .seed_key(SeedKey {
            token: "sk-existing",
            key_alias: Some("seeded"),
            budget_id: Some("budget-1"),
        })
        .await
        .expect("the seed");

    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::from([("g1".to_owned(), Vec::new())]));
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        token: Some(TOKEN.to_owned()),
        duration: Some("1d".to_owned()),
        models: vec!["pinned-model".to_owned()],
        aliases: map(json(r#"{"a": 1}"#)),
        config: map(json(r#"{"b": true}"#)),
        spend: Decimal::new(25, 1),
        key_max_budget: Some(Decimal::new(105, 1)),
        key_budget_duration: Some("2d".to_owned()),
        budget_id: Some("budget-1".to_owned()),
        max_budget: Some(Decimal::new(75, 1)),
        blocked: Some(false),
        budget_duration: Some("1d".to_owned()),
        user_id: Some("pinned-user".to_owned()),
        user_alias: Some("requested".to_owned()),
        team_id: Some("team-1".to_owned()),
        agent_id: Some("agent-1".to_owned()),
        user_email: Some("pinned@example.test".to_owned()),
        user_role: Some("internal_user".to_owned()),
        max_parallel_requests: Some(5_i64),
        metadata: map(json(
            r#"{"logging": [{"callback_vars": {"api_key": "sk-callback"}}]}"#,
        )),
        tpm_limit: Some(100_i64),
        rpm_limit: Some(200_i64),
        tpd_limit: Some(300_i64),
        key_alias: Some("pinned".to_owned()),
        allowed_cache_controls: vec![text("no-cache")],
        permissions: map(json(r#"{"get_spend_routes": true}"#)),
        model_max_budget: map(json(r#"{"gpt-4o": {"max_budget": 12}}"#)),
        budget_fallbacks: Some(BTreeMap::from([(
            "gpt-4o".to_owned(),
            vec!["claude".to_owned()],
        )])),
        teams: Some(vec!["team-a".to_owned()]),
        organization_id: Some("org-1".to_owned()),
        created_by: Some("admin".to_owned()),
        updated_by: Some("admin".to_owned()),
        allowed_routes: vec!["/chat".to_owned()],
        key_type: Some("default".to_owned()),
        object_permission_id: Some("op-1".to_owned()),
        router_settings: Some(object(r#"{"num_retries": 1}"#)),
        access_group_ids: Some(vec!["g1".to_owned()]),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let row = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect("the pinned key");
    let hashed = hash_token(TOKEN);
    assert_eq!(row.get("token"), Some(&text(TOKEN)));
    assert_eq!(row.get("token_id"), Some(&text(&hashed)));
    assert_eq!(row.get("key_alias"), Some(&text("pinned")));

    let stored = database
        .key_row(TOKEN)
        .await
        .expect("the row read")
        .expect("the pinned key row");
    assert_eq!(field(&stored, "token"), &text(&hashed));
    assert_eq!(field(&stored, "key_name"), &text("sk-...cdef"));
    assert_eq!(field(&stored, "key_alias"), &text("pinned"));
    assert_eq!(field(&stored, "expires"), &text("2026-05-02T10:00:00.123"));
    assert_eq!(field(&stored, "models"), &strings(&["pinned-model"]));
    for name in ["aliases", "config", "permissions"] {
        assert_eq!(field(&stored, name), field(&row, name), "{name}");
    }
    assert_eq!(field(&stored, "metadata"), field(&row, "metadata"));
    let metadata = serde_json::to_string(field(&stored, "metadata")).expect("the metadata renders");
    assert!(!metadata.contains("sk-callback"));
    assert!(metadata.contains("litellm_enc::"));
    assert_eq!(
        field(&stored, "model_max_budget"),
        &json(r#"{"gpt-4o":{"max_budget":12}}"#)
    );
    assert_eq!(
        field(&stored, "budget_fallbacks"),
        &json(r#"{"gpt-4o":["claude"]}"#)
    );
    assert_eq!(
        field(&stored, "router_settings"),
        &json(r#"{"num_retries":1}"#)
    );
    assert_eq!(
        field(&stored, "allowed_cache_controls"),
        &strings(&["no-cache"])
    );
    assert_eq!(field(&stored, "allowed_routes"), &strings(&["/chat"]));
    assert_eq!(field(&stored, "access_group_ids"), &strings(&["g1"]));
    assert_eq!(field(&stored, "key_type"), &text("default"));
    assert_eq!(field(&stored, "blocked"), &JsonData::Bool(false));
    assert_eq!(field(&stored, "spend"), &json("2.5"));
    assert_eq!(field(&stored, "max_budget"), &json("10.5"));
    assert_eq!(field(&stored, "total_spend"), &json("0"));
    assert_eq!(field(&stored, "user_id"), &text("pinned-user"));
    assert_eq!(field(&stored, "team_id"), &text("team-1"));
    assert_eq!(field(&stored, "agent_id"), &text("agent-1"));
    assert_eq!(field(&stored, "project_id"), &JsonData::Null);
    assert_eq!(field(&stored, "organization_id"), &text("org-1"));
    assert_eq!(field(&stored, "object_permission_id"), &text("op-1"));
    assert_eq!(field(&stored, "budget_id"), &text("budget-1"));
    assert_eq!(field(&stored, "created_by"), &text("admin"));
    assert_eq!(field(&stored, "updated_by"), &text("admin"));
    assert_eq!(field(&stored, "tpm_limit"), &json("100"));
    assert_eq!(field(&stored, "rpm_limit"), &json("200"));
    assert_eq!(field(&stored, "tpd_limit"), &json("300"));
    assert_eq!(field(&stored, "max_parallel_requests"), &json("5"));
    assert_eq!(field(&stored, "budget_duration"), &text("2d"));
    assert_eq!(
        field(&stored, "budget_reset_at"),
        &text("2026-05-03T00:00:00")
    );
    assert_eq!(field(&stored, "budget_limits"), &JsonData::Null);
    assert_eq!(field(&stored, "auto_rotate"), &JsonData::Bool(false));
    assert_eq!(field(&stored, "rotation_count"), &json("0"));
    assert_eq!(field(&stored, "settings_updated_at"), &JsonData::Null);
    assert_eq!(field(&stored, "last_active"), &JsonData::Null);
    let relation = JsonData::Object(
        database
            .budget_row("budget-1")
            .await
            .expect("the row read")
            .expect("the seeded budget"),
    );
    assert_eq!(row.get("litellm_budget_table"), Some(&relation));
    let created = returned_text(&row, "created_at");
    let updated = returned_text(&row, "updated_at");
    assert_eq!(created, updated);
    assert_eq!(
        instant(&created),
        naive_utc(&stored_text(&stored, "created_at"))
    );

    let user = database
        .user_row("pinned-user")
        .await
        .expect("the row read")
        .expect("the seeded user");
    assert_eq!(field(&user, "user_alias"), &text("seed"));
    assert_eq!(field(&user, "spend"), &json("9"));
    assert_eq!(field(&user, "models"), &strings(&["seed-model"]));
    assert_eq!(field(&user, "max_budget"), &JsonData::Null);

    let conflict = GenerateKeyInput {
        token: Some("sk-existing".to_owned()),
        user_id: Some("pinned-user".to_owned()),
        key_alias: Some("requested".to_owned()),
        ..empty_input()
    };
    let row = generate_key_helper_fn(&state, &conflict, &cipher, &random)
        .await
        .expect("the conflicting key");
    assert_eq!(row.get("key_alias"), Some(&text("requested")));
    assert_eq!(row.get("token_id"), Some(&text(&hash_token("sk-existing"))));
    assert_eq!(row.get("budget_id"), Some(&JsonData::Null));
    assert_eq!(row.get("litellm_budget_table"), Some(&relation));
    assert_eq!(
        database
            .key_count("sk-existing")
            .await
            .expect("the row read"),
        1
    );
    let stored = database
        .key_row("sk-existing")
        .await
        .expect("the row read")
        .expect("the seeded key");
    assert_eq!(field(&stored, "key_alias"), &text("seeded"));
    database.close().await.expect("the database closes");
}

pub(super) async fn failure_effects() {
    let database = TestDatabase::start().await.expect("the test database");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();

    let rejected_user = GenerateKeyInput {
        token: Some("sk-fail-user".to_owned()),
        user_id: Some("reject-user".to_owned()),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let error = generate_key_helper_fn(&state, &rejected_user, &cipher, &random)
        .await
        .expect_err("the user check");
    assert!(matches!(error, KeyPersistenceError::Raised(_)));
    assert_eq!(error.response(), (Some(500_u16), Some(DetailShape::Error)));
    assert_eq!(
        database
            .user_row("reject-user")
            .await
            .expect("the row read"),
        None
    );
    assert_eq!(
        database
            .key_count("sk-fail-user")
            .await
            .expect("the row read"),
        0
    );

    let rejected_key = GenerateKeyInput {
        token: Some("sk-fail-key".to_owned()),
        user_id: Some("stays-user".to_owned()),
        key_alias: Some("reject-key".to_owned()),
        ..empty_input()
    };
    let error = generate_key_helper_fn(&state, &rejected_key, &cipher, &random)
        .await
        .expect_err("the key check");
    assert!(matches!(error, KeyPersistenceError::Raised(_)));
    assert_eq!(error.response(), (Some(500_u16), Some(DetailShape::Error)));
    assert!(
        database
            .user_row("stays-user")
            .await
            .expect("the row read")
            .is_some()
    );
    assert_eq!(
        database
            .key_count("sk-fail-key")
            .await
            .expect("the row read"),
        0
    );

    let mut failing_groups =
        ScriptedKeyDatabase::new(BTreeMap::from([("g1".to_owned(), Vec::new())]));
    failing_groups.fail_statement = Some(KeyMembershipStatement::Attach);
    let failed_sync = GenerateKeyInput {
        token: Some("sk-fail-sync".to_owned()),
        user_id: Some("sync-user".to_owned()),
        access_group_ids: Some(vec!["g1".to_owned()]),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &failing_groups,
        &cache,
        &settings,
        &ports,
    );
    let error = generate_key_helper_fn(&state, &failed_sync, &cipher, &random)
        .await
        .expect_err("the group sync");
    assert!(matches!(error, KeyPersistenceError::Raised(_)));
    assert_eq!(error.response(), (Some(500_u16), Some(DetailShape::Error)));
    assert!(
        database
            .user_row("sync-user")
            .await
            .expect("the row read")
            .is_some()
    );
    assert!(
        database
            .key_row("sk-fail-sync")
            .await
            .expect("the row read")
            .is_some()
    );
    database.close().await.expect("the database closes");
}
