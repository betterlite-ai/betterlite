use std::collections::BTreeMap;

use betterlite_db::postgres_store::session::PostgresStore;

use betterlite_server_management::access_group_sync::fixtures::{
    ScriptedCache, ScriptedKeyDatabase,
};
use betterlite_server_management::key_access::error::DetailShape;
use betterlite_server_management::key_policy_fields::rotation::{
    ALIAS_REQUIRED_MESSAGE, RotationError,
};

use super::super::error::{GenerationFailure, KeyPersistenceError};
use super::super::fixtures::database::TestDatabase;
use super::super::generation::generate_key_helper_fn;
use super::super::input::GenerateKeyInput;
use super::super::settings::KeyPersistenceSettings;
use super::support::{CountingNonces, Ports, cipher, empty_input, fixture, settings};

#[tokio::test]
async fn rotation_alias_required_without_alias() {
    let database = TestDatabase::start().await.expect("the test database");
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = KeyPersistenceSettings {
        store_virtual_keys: true,
        ..settings()
    };
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        token: Some("sk-rotation-alias".to_owned()),
        user_id: Some("rotation-user".to_owned()),
        auto_rotate: Some(true),
        rotation_interval: Some("30d".to_owned()),
        ..empty_input()
    };
    let state = fixture.state(
        Some(database.store()),
        &membership,
        &cache,
        &settings,
        &ports,
    );
    let error = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect_err("a missing key_alias with stored rotation");
    let KeyPersistenceError::RotationAlias(exception) = &error else {
        panic!("the rotation ProxyException, found {error:?}");
    };
    assert_eq!(exception.message, ALIAS_REQUIRED_MESSAGE);
    assert_eq!(exception.error_type, "bad_request_error");
    assert_eq!(exception.param.as_deref(), Some("key_alias"));
    assert_eq!(exception.code, "400");
    assert_eq!(error.to_string(), ALIAS_REQUIRED_MESSAGE);
    assert_eq!(error.response(), (None, None));
    assert_eq!(
        database
            .user_row("rotation-user")
            .await
            .expect("the row read"),
        None
    );
    assert_eq!(
        database
            .key_count("sk-rotation-alias")
            .await
            .expect("the row read"),
        0
    );
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn rotation_clock_failure_stays_500() {
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let cipher = cipher();
    let random = CountingNonces::default();
    let store = PostgresStore { pool: None };
    let input = GenerateKeyInput {
        token: Some("sk-rotation-clock".to_owned()),
        auto_rotate: Some(true),
        rotation_interval: Some("not-a-duration".to_owned()),
        ..empty_input()
    };
    let state = fixture.state(Some(&store), &membership, &cache, &settings, &ports);
    let error = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect_err("the rotation interval does not parse");
    assert!(matches!(
        &error,
        KeyPersistenceError::Raised(failure)
            if matches!(failure.as_ref(), GenerationFailure::Rotation(RotationError::Clock(_)))
    ));
    assert_eq!(error.to_string(), "Internal Server Error.");
    assert_eq!(error.response(), (Some(500_u16), Some(DetailShape::Error)));
}
