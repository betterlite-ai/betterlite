#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::auth_context_sources::sso::abbreviate_api_key;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use chrono::{DateTime, TimeDelta, Utc};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};

use crate::key_fields::response::GenerateKeyResponse;
use crate::key_rotation_write::effects::RotationEffects as _;
use crate::key_rotation_write::error::{RotationError, TokenError};
use crate::key_rotation_write::tests::fixtures::database::TestDatabase;
use crate::key_rotation_write::tests::fixtures::database::effects::{DbEffects, Failure};
use crate::key_rotation_write::tests::fixtures::recorder::{
    AliasCall, Call, DeprecatedCall, EndUserBudgetCall, GroupUpdate, PolicyCall, QueueCall,
    Recorder, SyncCall, TokenUpdate,
};
use crate::key_rotation_write::tests::fixtures::support::{
    CHANGED_BY, CountingRandom, FixedRandom, OLD_KEY, Run, TestPolicy, data, old_hash,
};
use crate::key_rotation_write::writes::upsert_deprecated_key;

fn find_update(recorder: &Recorder) -> BTreeMap<String, JsonData> {
    recorder
        .calls()
        .into_iter()
        .find_map(Call::update)
        .expect("update_token ran")
}

fn find_queue(recorder: &Recorder) -> QueueCall {
    recorder
        .calls()
        .into_iter()
        .find_map(Call::queue)
        .expect("queue_rotated ran")
}

fn find_prepare_request(recorder: &Recorder) -> BTreeMap<String, JsonData> {
    recorder
        .calls()
        .into_iter()
        .find_map(Call::prepare)
        .expect("prepare ran")
}

fn find_deprecated(recorder: &Recorder) -> Option<DeprecatedCall> {
    recorder.calls().into_iter().find_map(Call::deprecated)
}

fn find_alias(recorder: &Recorder) -> Option<AliasCall> {
    recorder.calls().into_iter().find_map(Call::alias)
}

fn find_policy(recorder: &Recorder) -> PolicyCall {
    recorder
        .calls()
        .into_iter()
        .find_map(Call::policy)
        .expect("unified_policy ran")
}

fn find_sync(recorder: &Recorder) -> SyncCall {
    recorder
        .calls()
        .into_iter()
        .find_map(Call::sync)
        .expect("sync_groups ran")
}

fn find_invalidate(recorder: &Recorder) -> [Option<String>; 2] {
    recorder
        .calls()
        .into_iter()
        .find_map(Call::invalidate)
        .expect("invalidate_permissions ran")
}

fn find_deleted(recorder: &Recorder) -> Option<String> {
    recorder.calls().into_iter().find_map(|call| {
        let Call::DeleteKeyCache(hashed) = call else {
            return None;
        };
        Some(hashed)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WrittenToken {
    token: Option<JsonData>,
}

fn find_update_hash(recorder: &Recorder) -> Option<WrittenToken> {
    recorder.calls().into_iter().find_map(|call| {
        let Call::UpdateToken(data) = call else {
            return None;
        };
        Some(WrittenToken {
            token: data.get("token").cloned(),
        })
    })
}

fn position(recorder: &Recorder, name: &str) -> Option<usize> {
    recorder.names().iter().position(|step| *step == name)
}

fn assert_order(recorder: &Recorder, first: &str, second: &str) {
    let first_at = position(recorder, first).expect("the earlier step ran");
    let second_at = position(recorder, second).expect("the later step ran");
    assert!(first_at < second_at, "{first} must run before {second}");
}

fn ran(recorder: &Recorder, name: &str) -> bool {
    position(recorder, name).is_some()
}

fn raw_response_key(response: &GenerateKeyResponse) -> String {
    response
        .response
        .key
        .as_ref()
        .and_then(Option::as_ref)
        .map(|key| key.expose_secret().to_owned())
        .expect("the response carries the raw key")
}

fn zero_bytes(count: usize) -> String {
    URL_SAFE_NO_PAD.encode(vec![0_u8; count])
}

fn find_organization(recorder: &Recorder) -> Option<String> {
    recorder.calls().into_iter().find_map(Call::organization)
}

fn caps() -> UpperboundKeyGenerateParams {
    UpperboundKeyGenerateParams {
        max_budget: Some(Decimal::new(10, 0)),
        budget_duration: Some(String::from("1d")),
        duration: Some(String::from("1d")),
        max_parallel_requests: Some(5),
        tpm_limit: Some(100),
        rpm_limit: Some(100),
    }
}

async fn assert_rotated_row(database: &TestDatabase, new_hash: &str, raw: &str) {
    let (token, key_name, settings) = database
        .current_row(new_hash)
        .await
        .expect("the rotated row exists");
    assert_eq!(token, new_hash);
    let abbreviation = abbreviate_api_key(&SecretString::from(raw), 16);
    assert_eq!(key_name, Some(abbreviation));
    assert!(settings.is_some(), "the rotated row is settings-stamped");
    assert!(
        database.current_row(&old_hash()).await.is_none(),
        "the old token hash no longer resolves"
    );
}

async fn assert_archive_and_grace(database: &TestDatabase, new_hash: &str, now: DateTime<Utc>) {
    let (archived, changed_by, deleted_at) = database
        .deleted_row(&old_hash())
        .await
        .expect("the old row is archived");
    assert_eq!(archived, old_hash());
    assert_eq!(changed_by.as_deref(), Some(CHANGED_BY));
    assert_eq!(
        deleted_at,
        now.naive_utc(),
        "the archive clock stamps deleted_at"
    );
    let (active, revoke_at) = database
        .deprecated_row(&old_hash())
        .await
        .expect("the overlap row exists");
    assert_eq!(active, new_hash);
    assert_eq!(
        revoke_at,
        now.checked_add_signed(TimeDelta::hours(1))
            .expect("the grace instant fits")
            .naive_utc()
    );
}

const ROTATED_STEPS: [&str; 17] = [
    "output_token_estimates",
    "batch_limits",
    "end_user_budget",
    "update_hook",
    "prepare",
    "validate_alias",
    "unified_policy",
    "object_permission",
    "jwt_mapping_keys",
    "archive",
    "deprecated",
    "update_token",
    "invalidate_permissions",
    "delete_key_cache",
    "evict_mappings",
    "sync_groups",
    "queue_rotated",
];

fn assert_effect_order(recorder: &Recorder) {
    assert_eq!(
        recorder.names(),
        ROTATED_STEPS,
        "the production effects record every step in the source's order"
    );
}

async fn assert_rotated_state(
    database: &TestDatabase,
    effects: &DbEffects,
    raw: &str,
    now: DateTime<Utc>,
) {
    let new_hash = hash_token(raw);
    assert_eq!(
        find_update_hash(&effects.recorder),
        Some(WrittenToken {
            token: Some(JsonData::String(new_hash.clone())),
        }),
        "the update writes the new token hash"
    );
    assert_rotated_row(database, &new_hash, raw).await;
    assert_eq!(
        database.updated_at(&new_hash).await,
        Some(now.naive_utc()),
        "the rotated row is stamped with the rotation time"
    );
    assert_archive_and_grace(database, &new_hash, now).await;
    assert_eq!(
        find_invalidate(&effects.recorder),
        [
            Some(String::from("perm-old")),
            Some(String::from("perm-new"))
        ]
    );
    assert_eq!(find_queue(&effects.recorder).key, raw);
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let database = TestDatabase::start().await;
    let run = Run::new()
        .with_data(data(r#"{"metadata": {"tier": "gold"}}"#))
        .with_grace("1h");
    database.seed(&run.existing).await;
    let effects = DbEffects::new(database.store(), run.now);
    let response = run
        .execute_with(
            &effects,
            &TestPolicy { allow: true },
            &FixedRandom { byte: 0 },
        )
        .await
        .expect("the write service rotates");
    assert_eq!(
        response.response.updated_at.flatten().map(Timestamp::utc),
        Some(run.now),
        "the response carries the freshly stamped updated_at"
    );
    let raw = raw_response_key(&response);
    assert_rotated_state(&database, &effects, &raw, run.now).await;
    assert_effect_order(&effects.recorder);
    effects
        .organization("org-2")
        .await
        .expect("the organization guard records its check");
    assert_eq!(
        find_organization(&effects.recorder),
        Some(String::from("org-2"))
    );
    let pool = database.pool.clone();
    database.close().await;
    assert!(pool.get().await.is_err(), "close shuts the fixture pool");
}

async fn failing_setup(database: &TestDatabase, key: &str, failure: Failure) -> (Run, DbEffects) {
    let hashed_key = hash_token(key);
    let mut run = Run::new().with_grace("1h");
    run.key = String::from(key);
    run.hashed_key = hashed_key.clone();
    run.existing.token = Some(SecretString::from(hashed_key));
    database.seed(&run.existing).await;
    let mut effects = DbEffects::new(database.store(), run.now);
    effects.failure = Some(failure);
    (run, effects)
}

async fn rotation_error(run: &Run, effects: &DbEffects) -> RotationError {
    run.execute_with(
        effects,
        &TestPolicy { allow: true },
        &FixedRandom { byte: 0 },
    )
    .await
    .err()
    .expect("the rotation fails")
}

const UPDATE_KEY: &str = "sk-update-failure";
const DEPRECATED_KEY: &str = "sk-deprecated-failure";
const PERMISSION_KEY: &str = "sk-permission-failure";

async fn assert_untouched_key(database: &TestDatabase, key_hash: &str) {
    assert!(
        database.current_row(key_hash).await.is_some(),
        "the key row is still current"
    );
    assert!(
        database.deleted_row(key_hash).await.is_none(),
        "the key row was not archived"
    );
    assert!(
        database.deprecated_row(key_hash).await.is_none(),
        "no overlap row was written"
    );
}

async fn archive_failure(database: &TestDatabase) {
    let (run, effects) = failing_setup(database, OLD_KEY, Failure::Archive).await;
    let error = rotation_error(&run, &effects).await;
    assert!(matches!(error, RotationError::Writes(_)));
    assert_untouched_key(database, &old_hash()).await;
    assert!(!ran(&effects.recorder, "invalidate_permissions"));
}

async fn update_failure(database: &TestDatabase) {
    let (run, effects) = failing_setup(database, UPDATE_KEY, Failure::UpdateColumn).await;
    let error = rotation_error(&run, &effects).await;
    assert!(matches!(error, RotationError::Writes(_)));
    let (token, _, settings) = database
        .current_row(&run.hashed_key)
        .await
        .expect("the old key row survives");
    assert_eq!(token, run.hashed_key);
    assert!(settings.is_none());
    assert!(database.deleted_row(&run.hashed_key).await.is_some());
    assert!(database.deprecated_row(&run.hashed_key).await.is_some());
    assert!(!ran(&effects.recorder, "invalidate_permissions"));
    assert!(!ran(&effects.recorder, "queue_rotated"));
}

async fn deprecated_failure(database: &TestDatabase) {
    let (run, effects) = failing_setup(database, DEPRECATED_KEY, Failure::Deprecated).await;
    let response = run
        .execute_with(
            &effects,
            &TestPolicy { allow: true },
            &FixedRandom { byte: 0 },
        )
        .await
        .expect("a failed overlap insert is swallowed");
    assert!(!raw_response_key(&response).is_empty());
    let rotated_hash = hash_token(&raw_response_key(&response));
    assert!(database.deprecated_row(&run.hashed_key).await.is_none());
    assert_eq!(database.deprecated_count(&run.hashed_key).await, 0);
    assert!(database.deleted_row(&run.hashed_key).await.is_some());
    assert!(
        database.current_row(&rotated_hash).await.is_some(),
        "the key rotated despite the overlap failure"
    );
}

async fn permission_failure(database: &TestDatabase) {
    let (run, effects) = failing_setup(database, PERMISSION_KEY, Failure::Permission).await;
    let error = rotation_error(&run, &effects).await;
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "object_permission"
        }
    ));
    assert_untouched_key(database, &run.hashed_key).await;
    assert!(!ran(&effects.recorder, "invalidate_permissions"));
}

#[tokio::test]
async fn postgres_failure_effects() {
    let database = TestDatabase::start().await;
    archive_failure(&database).await;
    update_failure(&database).await;
    deprecated_failure(&database).await;
    permission_failure(&database).await;
    database.close().await;
}

mod events;
mod fixtures;
mod grace;
mod order;
mod policy;
mod token;
