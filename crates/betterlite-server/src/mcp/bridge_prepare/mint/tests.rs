#![cfg(test)]
use super::MintPreparation as _;
use crate::mcp::active_subjects::SubjectReadError;
use crate::mcp::bridge_prepare::{BridgeMintSettings, BridgePrep};
use crate::mcp::credential_write::JwtKeyMapping;
use crate::mcp::credential_write::tests::key;
use crate::mcp::credential_write::tests::{headers, jwt, subjects};
use betterlite_mcp::bridge_mint::error::BridgeMintError;
use betterlite_mcp::envelope::models::SubjectType;
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;
#[tokio::test]
async fn master_key_precedes_identity_and_identity_skips_jwt() {
    let mut prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            derived_keys: Arc::default(),
            master_key: None,
            jwt_client_field_set: true,
        },
    };
    assert_eq!(
        prep.prepare_bridge_mint(&headers("a.b.c"), "server", Some("user"))
            .await
            .unwrap_err(),
        BridgeMintError::NotConfigured
    );
    prep.settings.master_key = Some(SecretString::from("master"));
    let ready = prep
        .prepare_bridge_mint(&headers("a.b.c"), "server", Some("user"))
        .await
        .unwrap();
    assert_eq!(ready.identity.subject_type, SubjectType::UserId);
    assert_eq!(ready.identity.subject, "user");
    assert_eq!(ready.identity.server_id, "server");
    assert!(prep.jwt.calls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn jwt_policy_precedes_resolution() {
    let mut prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            derived_keys: Arc::default(),
            master_key: Some(SecretString::from("master")),
            jwt_client_field_set: true,
        },
    };
    assert_eq!(
        prep.prepare_bridge_mint(&headers("a.b.c"), "server", None)
            .await
            .unwrap_err(),
        BridgeMintError::JwtClientPolicyUnsupported
    );
    assert!(prep.jwt.calls.lock().unwrap().is_empty());
    prep.settings.jwt_client_field_set = false;
    assert_eq!(
        prep.prepare_bridge_mint(&headers("a.b.c"), "server", None)
            .await
            .unwrap_err(),
        BridgeMintError::NoIdentity
    );
}
#[tokio::test]
async fn mapped_jwt_requires_a_hash() {
    let mut admission = jwt();
    admission.mapping = true;
    admission.mapped = Ok(JwtKeyMapping::Mapped(Box::new(key(
        r#"{"token":"mapped-hash"}"#,
    ))));
    let mut prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: admission,
        settings: BridgeMintSettings {
            derived_keys: Arc::default(),
            master_key: Some(SecretString::from("master")),
            jwt_client_field_set: false,
        },
    };
    let ready = prep
        .prepare_bridge_mint(&headers("a.b.c"), "server", None)
        .await
        .unwrap();
    assert_eq!(ready.identity.subject_type, SubjectType::KeyHash);
    assert_eq!(ready.identity.subject, "mapped-hash");
    prep.jwt.mapped = Ok(JwtKeyMapping::Mapped(Box::new(key(r#"{"token":""}"#))));
    assert_eq!(
        prep.prepare_bridge_mint(&headers("a.b.c"), "server", None)
            .await
            .unwrap_err(),
        BridgeMintError::NoIdentity
    );
}
#[rstest]
#[case::refused(SubjectReadError::Refused, BridgeMintError::NoIdentity)]
#[case::unavailable(SubjectReadError::Unavailable, BridgeMintError::IdentityUnavailable)]
#[case::fault(SubjectReadError::Faulted, BridgeMintError::IdentityFaulted)]
#[case::other(SubjectReadError::Other, BridgeMintError::IdentityUnresolvable)]
#[tokio::test]
async fn key_failures(#[case] failure: SubjectReadError, #[case] expected: BridgeMintError) {
    let mut prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            derived_keys: Arc::default(),
            master_key: Some(SecretString::from("master")),
            jwt_client_field_set: false,
        },
    };
    prep.subjects.store.key = Err(failure);
    assert_eq!(
        prep.prepare_bridge_mint(&headers("key"), "server", None)
            .await
            .unwrap_err(),
        expected
    );
}
#[tokio::test]
async fn ordinary_key_uses_resolved_hash() {
    let prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            derived_keys: Arc::default(),
            master_key: Some(SecretString::from("master")),
            jwt_client_field_set: false,
        },
    };
    let ready = prep
        .prepare_bridge_mint(&headers("key"), "server", None)
        .await
        .unwrap();
    assert_eq!(ready.identity.subject_type, SubjectType::KeyHash);
    assert_eq!(
        ready.identity.subject,
        "2c70e12b7a0646f92279f427c7b38e7334d8e5389cff167a1dc30e73f826b683"
    );
    assert!(prep.jwt.calls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn empty_master_refuses_identity() {
    let prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            derived_keys: Arc::default(),
            master_key: Some(SecretString::from("")),
            jwt_client_field_set: false,
        },
    };
    assert_eq!(
        prep.prepare_bridge_mint(&headers("key"), "server", Some("user"))
            .await
            .unwrap_err(),
        BridgeMintError::NotConfigured
    );
}

#[tokio::test]
async fn closed_derivations_refuse_mint() {
    let prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            master_key: Some(SecretString::from("master")),
            jwt_client_field_set: false,
            derived_keys: Arc::default(),
        },
    };
    prep.settings.derived_keys.shutdown().await;
    assert_eq!(
        prep.prepare_bridge_mint(&headers("key"), "server", Some("user"))
            .await
            .unwrap_err(),
        BridgeMintError::NotConfigured
    );
}
