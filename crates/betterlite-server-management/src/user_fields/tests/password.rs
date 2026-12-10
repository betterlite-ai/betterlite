use std::sync::{Mutex, PoisonError};

use betterlite_config::sections::password_policy;
use betterlite_db::budget_permission_rows::JsonData;

use super::support::{RecordingBreach, RecordingHasher, fields, text};
use crate::password_policy::error::PasswordError;
use crate::user_fields::password::{PasswordDeps, PasswordFieldError, hash_password_in_dict};

const VALID: &str = "CorrectHorse9!";

#[tokio::test]
async fn password_absent_null_empty() {
    let policy = password_policy::Settings::default();
    let hasher = RecordingHasher {
        hash: "argon2-hash".to_owned(),
        failure: false,
        calls: Mutex::new(0),
    };
    let breach = RecordingBreach {
        failure: None,
        calls: Mutex::new(0),
    };
    let deps = PasswordDeps {
        policy: &policy,
        hashing: &hasher,
        breach: &breach,
    };

    let mut absent = fields(&[("user_email", text("a@example.com"))]);
    hash_password_in_dict(&deps, &mut absent, false)
        .await
        .unwrap();
    assert_eq!(absent, fields(&[("user_email", text("a@example.com"))]));

    let mut explicit_null = fields(&[("password", JsonData::Null)]);
    hash_password_in_dict(&deps, &mut explicit_null, false)
        .await
        .unwrap();
    assert_eq!(explicit_null.get("password"), Some(&JsonData::Null),);
    assert!(!explicit_null.contains_key("password_reset_required"));
    assert!(!explicit_null.contains_key("last_breach_check_at"));

    let mut empty = fields(&[("password", text(""))]);
    let failure = hash_password_in_dict(&deps, &mut empty, false)
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        PasswordFieldError::Check(PasswordError::Policy { .. })
    ));
    assert_eq!(empty, fields(&[("password", text(""))]));
    assert_eq!(
        *hasher.calls.lock().unwrap_or_else(PoisonError::into_inner),
        0
    );
}

// the declared request type makes a non-text password a type error that names the field, even when prevalidated
#[tokio::test]
async fn password_non_text_rejected() {
    let policy = password_policy::Settings::default();
    let hasher = RecordingHasher {
        hash: "argon2-hash".to_owned(),
        failure: false,
        calls: Mutex::new(0),
    };
    let breach = RecordingBreach {
        failure: None,
        calls: Mutex::new(0),
    };
    let deps = PasswordDeps {
        policy: &policy,
        hashing: &hasher,
        breach: &breach,
    };

    let mut data = fields(&[("password", JsonData::Bool(true))]);
    let failure = hash_password_in_dict(&deps, &mut data, true)
        .await
        .unwrap_err();
    assert!(matches!(failure, PasswordFieldError::NotText));
    assert_eq!(data, fields(&[("password", JsonData::Bool(true))]));
    assert_eq!(
        *hasher.calls.lock().unwrap_or_else(PoisonError::into_inner),
        0
    );
}

#[tokio::test]
async fn password_prevalidated_hashes() {
    let policy = password_policy::Settings::default();
    let hasher = RecordingHasher {
        hash: "argon2-hash".to_owned(),
        failure: false,
        calls: Mutex::new(0),
    };
    let breach = RecordingBreach {
        failure: None,
        calls: Mutex::new(0),
    };
    let deps = PasswordDeps {
        policy: &policy,
        hashing: &hasher,
        breach: &breach,
    };

    let mut data = fields(&[
        ("password", text("short")),
        ("user_email", text("a@example.com")),
    ]);
    hash_password_in_dict(&deps, &mut data, true).await.unwrap();
    assert_eq!(data.get("password"), Some(&text("argon2-hash")));
    assert_eq!(
        data.get("password_reset_required"),
        Some(&JsonData::Bool(true))
    );
    assert_eq!(data.get("last_breach_check_at"), Some(&JsonData::Null));
    assert_eq!(
        *hasher.calls.lock().unwrap_or_else(PoisonError::into_inner),
        1
    );
    assert_eq!(
        *breach.calls.lock().unwrap_or_else(PoisonError::into_inner),
        0
    );
}

#[tokio::test]
async fn password_validation_no_mutation() {
    let policy = password_policy::Settings::default();

    let breached_hasher = RecordingHasher {
        hash: "argon2-hash".to_owned(),
        failure: false,
        calls: Mutex::new(0),
    };
    let breached_check = RecordingBreach {
        failure: Some(PasswordError::Breached),
        calls: Mutex::new(0),
    };
    let deps = PasswordDeps {
        policy: &policy,
        hashing: &breached_hasher,
        breach: &breached_check,
    };
    let mut data = fields(&[("password", text(VALID))]);
    let failure = hash_password_in_dict(&deps, &mut data, false)
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        PasswordFieldError::Check(PasswordError::Breached)
    ));
    assert_eq!(data, fields(&[("password", text(VALID))]));
    assert_eq!(
        *breached_hasher
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        0
    );
}

// a hashing failure leaves the plaintext untouched, the same way a policy failure does
#[tokio::test]
async fn password_hash_failure_no_mutation() {
    let policy = password_policy::Settings::default();
    let failing_hasher = RecordingHasher {
        hash: "argon2-hash".to_owned(),
        failure: true,
        calls: Mutex::new(0),
    };
    let breach = RecordingBreach {
        failure: None,
        calls: Mutex::new(0),
    };
    let failing_deps = PasswordDeps {
        policy: &policy,
        hashing: &failing_hasher,
        breach: &breach,
    };
    let mut unhashed = fields(&[("password", text(VALID))]);
    let hash_failure = hash_password_in_dict(&failing_deps, &mut unhashed, true)
        .await
        .unwrap_err();
    assert!(matches!(hash_failure, PasswordFieldError::Hash(_)));
    assert_eq!(unhashed, fields(&[("password", text(VALID))]));
}
