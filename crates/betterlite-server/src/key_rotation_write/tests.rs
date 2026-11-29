#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::auth_context_sources::sso::abbreviate_api_key;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use chrono::{DateTime, TimeDelta, Utc};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;

use crate::key_fields::response::GenerateKeyResponse;
use crate::key_rotation_write::error::{RotationError, TokenError};
use crate::key_rotation_write::fixtures::database::TestDatabase;
use crate::key_rotation_write::fixtures::database::effects::{DbEffects, Failure};
use crate::key_rotation_write::fixtures::recorder::{Call, GroupUpdate, Recorder, TokenUpdate};
use crate::key_rotation_write::fixtures::support::{
    CHANGED_BY, CountingRandom, FixedRandom, OLD_KEY, Run, TestPolicy, old_hash,
};
use crate::key_rotation_write::writes::upsert_deprecated_key;

fn find_update(recorder: &Recorder) -> BTreeMap<String, JsonData> {
    recorder
        .calls()
        .into_iter()
        .find_map(|call| {
            if let Call::UpdateToken(data) = call {
                Some(data)
            } else {
                None
            }
        })
        .expect("update_token ran")
}

fn find_queue(recorder: &Recorder) -> (Option<String>, bool, String) {
    recorder
        .calls()
        .into_iter()
        .find_map(|call| {
            if let Call::Queue {
                changed_by,
                has_data,
                key,
            } = call
            {
                Some((changed_by, has_data, key))
            } else {
                None
            }
        })
        .expect("queue_rotated ran")
}

fn find_prepare_request(recorder: &Recorder) -> BTreeMap<String, JsonData> {
    recorder
        .calls()
        .into_iter()
        .find_map(|call| {
            if let Call::Prepare { request, .. } = call {
                Some(request)
            } else {
                None
            }
        })
        .expect("prepare ran")
}

fn find_deprecated(recorder: &Recorder) -> Option<(String, String, DateTime<Utc>)> {
    recorder.calls().into_iter().find_map(|call| {
        if let Call::Deprecated {
            old_hash,
            new_hash,
            revoke_at,
        } = call
        {
            Some((old_hash, new_hash, revoke_at))
        } else {
            None
        }
    })
}

fn find_alias(recorder: &Recorder) -> Option<Option<String>> {
    recorder.calls().into_iter().find_map(|call| {
        if let Call::Alias(alias) = call {
            Some(alias)
        } else {
            None
        }
    })
}

fn find_policy(recorder: &Recorder) -> (bool, bool) {
    recorder
        .calls()
        .into_iter()
        .find_map(|call| {
            if let Call::Policy {
                regenerate,
                empty_body,
            } = call
            {
                Some((regenerate, empty_body))
            } else {
                None
            }
        })
        .expect("unified_policy ran")
}

fn find_sync(recorder: &Recorder) -> (String, String, GroupUpdate, Option<Vec<String>>) {
    recorder
        .calls()
        .into_iter()
        .find_map(|call| {
            if let Call::Sync {
                previous,
                new,
                update,
                existing,
            } = call
            {
                Some((previous, new, update, existing))
            } else {
                None
            }
        })
        .expect("sync_groups ran")
}

fn find_invalidate(recorder: &Recorder) -> [Option<String>; 2] {
    recorder
        .calls()
        .into_iter()
        .find_map(|call| {
            if let Call::Invalidate(ids) = call {
                Some(ids)
            } else {
                None
            }
        })
        .expect("invalidate_permissions ran")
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
    recorder.calls().into_iter().find_map(|call| {
        if let Call::Organization(organization_id) = call {
            Some(organization_id)
        } else {
            None
        }
    })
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

#[tokio::test]
async fn postgres_pinned_rows() {
    let database = TestDatabase::start().await;
    let run = Run::new()
        .with_data(json!({"metadata": {"tier": "gold"}}))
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
    let raw = raw_response_key(&response);
    let new_hash = hash_token(&raw);

    assert_eq!(
        effects.recorder.calls().into_iter().find_map(|call| {
            if let Call::UpdateToken(data) = call {
                Some(data.get("token").cloned())
            } else {
                None
            }
        }),
        Some(Some(JsonData::String(new_hash.clone())))
    );
    let (token, key_name, settings) = database
        .current_row(&new_hash)
        .await
        .expect("the rotated row exists");
    assert_eq!(token, new_hash);
    assert_eq!(
        key_name,
        Some(abbreviate_api_key(&SecretString::from(raw.clone()), 16))
    );
    assert!(settings.is_some(), "the rotated row is settings-stamped");
    assert!(
        database.current_row(&old_hash()).await.is_none(),
        "the old token hash no longer resolves"
    );

    let (archived, changed_by) = database
        .deleted_row(&old_hash())
        .await
        .expect("the old row is archived");
    assert_eq!(archived, old_hash());
    assert_eq!(changed_by.as_deref(), Some(CHANGED_BY));

    let (active, revoke_at) = database
        .deprecated_row(&old_hash())
        .await
        .expect("the overlap row exists");
    assert_eq!(active, new_hash);
    assert_eq!(revoke_at, (run.now + TimeDelta::hours(1)).naive_utc());

    assert_eq!(
        find_invalidate(&effects.recorder),
        [
            Some(String::from("perm-old")),
            Some(String::from("perm-new"))
        ]
    );
    assert_eq!(find_queue(&effects.recorder).2, raw);
    database.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let database = TestDatabase::start().await;

    let archive_run = Run::new().with_grace("1h");
    database.seed(&archive_run.existing).await;
    let mut archive_effects = DbEffects::new(database.store(), archive_run.now);
    archive_effects.failure = Some(Failure::Archive);
    let error = archive_run
        .execute_with(
            &archive_effects,
            &TestPolicy { allow: true },
            &FixedRandom { byte: 0 },
        )
        .await
        .err()
        .expect("the archive failure stops the rotation");
    assert!(matches!(error, RotationError::Writes(_)));
    assert!(database.deleted_row(&old_hash()).await.is_none());
    assert!(database.deprecated_row(&old_hash()).await.is_none());
    let (token, _, _) = database
        .current_row(&old_hash())
        .await
        .expect("the old key row survives");
    assert_eq!(token, old_hash());
    assert!(!ran(&archive_effects.recorder, "update_token"));
    assert!(!ran(&archive_effects.recorder, "invalidate_permissions"));

    let update_hash = hash_token("sk-update-failure");
    let mut update_run = Run::new().with_grace("1h");
    update_run.key = String::from("sk-update-failure");
    update_run.hashed_key = update_hash.clone();
    update_run.existing.token = Some(SecretString::from(update_hash.clone()));
    database.seed(&update_run.existing).await;
    let mut update_effects = DbEffects::new(database.store(), update_run.now);
    update_effects.failure = Some(Failure::UpdateColumn);
    let error = update_run
        .execute_with(
            &update_effects,
            &TestPolicy { allow: true },
            &FixedRandom { byte: 0 },
        )
        .await
        .err()
        .expect("the token update failure stops the rotation");
    assert!(matches!(error, RotationError::Writes(_)));
    assert!(
        database.deleted_row(&update_hash).await.is_some(),
        "the archive row survives the failed key write"
    );
    assert!(
        database.deprecated_row(&update_hash).await.is_some(),
        "the overlap row survives the failed key write"
    );
    let (token, _, settings) = database
        .current_row(&update_hash)
        .await
        .expect("the old key row survives");
    assert_eq!(token, update_hash);
    assert!(settings.is_none());
    assert!(!ran(&update_effects.recorder, "invalidate_permissions"));
    assert!(!ran(&update_effects.recorder, "queue_rotated"));

    let deprecated_hash = hash_token("sk-deprecated-failure");
    let mut deprecated_run = Run::new().with_grace("1h");
    deprecated_run.key = String::from("sk-deprecated-failure");
    deprecated_run.hashed_key = deprecated_hash.clone();
    deprecated_run.existing.token = Some(SecretString::from(deprecated_hash.clone()));
    database.seed(&deprecated_run.existing).await;
    let mut deprecated_effects = DbEffects::new(database.store(), deprecated_run.now);
    deprecated_effects.failure = Some(Failure::Deprecated);
    let response = deprecated_run
        .execute_with(
            &deprecated_effects,
            &TestPolicy { allow: true },
            &FixedRandom { byte: 0 },
        )
        .await
        .expect("a failed overlap insert is swallowed");
    let rotated_hash = hash_token(&raw_response_key(&response));
    assert!(database.deprecated_row(&deprecated_hash).await.is_none());
    assert!(database.deleted_row(&deprecated_hash).await.is_some());
    assert!(
        database.current_row(&rotated_hash).await.is_some(),
        "the key rotated despite the overlap failure"
    );

    let permission_hash = hash_token("sk-permission-failure");
    let mut permission_run = Run::new();
    permission_run.key = String::from("sk-permission-failure");
    permission_run.hashed_key = permission_hash.clone();
    permission_run.existing.token = Some(SecretString::from(permission_hash.clone()));
    database.seed(&permission_run.existing).await;
    let mut permission_effects = DbEffects::new(database.store(), permission_run.now);
    permission_effects.failure = Some(Failure::Permission);
    let error = permission_run
        .execute_with(
            &permission_effects,
            &TestPolicy { allow: true },
            &FixedRandom { byte: 0 },
        )
        .await
        .err()
        .expect("the object permission failure stops the rotation");
    assert!(matches!(
        error,
        RotationError::Effect {
            effect: "object_permission",
            ..
        }
    ));
    assert!(database.deleted_row(&permission_hash).await.is_none());
    assert!(database.deprecated_row(&permission_hash).await.is_none());
    assert_eq!(
        database
            .current_row(&permission_hash)
            .await
            .expect("the old key row survives")
            .0,
        permission_hash
    );
    assert!(!ran(&permission_effects.recorder, "invalidate_permissions"));

    database.close().await;
}

mod events;
mod grace;
mod order;
mod policy;
mod token;
