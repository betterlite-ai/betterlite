#![cfg(test)]
use super::RefreshPreparation as _;
use crate::mcp::active_subjects::SubjectReadError;
use crate::mcp::bridge_prepare::mint::MintPreparation as _;
use crate::mcp::bridge_prepare::{BridgeMintSettings, BridgePrep};
use crate::mcp::credential_write::tests::{Jwt, Store, headers, jwt, subjects};
use crate::mcp::request_admission::derived_keys::DerivedKeys;
use betterlite_mcp::bridge_mint::error::BridgeMintError;
use betterlite_mcp::envelope::models::SubjectType;
use betterlite_mcp::envelope::{
    EnvelopeIdentity, RefreshCredential, SealedEnvelope, mint_refresh_envelope,
};
use betterlite_secrets::secret_codec::OsNonces;
use chrono::{DateTime, Utc};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use std::sync::Arc;
#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[case::foreign(Some("upstream-refresh"))]
#[tokio::test]
async fn refuses_unsealed_refresh(#[case] candidate: Option<&str>) {
    let mut prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            derived_keys: Arc::default(),
            master_key: None,
            jwt_client_field_set: false,
        },
    };
    let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
    assert_eq!(
        prep.prepare_bridge_refresh("server", candidate, now)
            .await
            .unwrap_err(),
        BridgeMintError::NotConfigured
    );
    prep.settings.master_key = Some(SecretString::from("master"));
    assert_eq!(
        prep.prepare_bridge_refresh("server", candidate, now)
            .await
            .unwrap_err(),
        BridgeMintError::InvalidRefresh
    );
}
#[rstest]
#[case::refused(SubjectReadError::Refused, BridgeMintError::InvalidRefresh)]
#[case::unavailable(SubjectReadError::Unavailable, BridgeMintError::IdentityUnavailable)]
#[case::fault(SubjectReadError::Faulted, BridgeMintError::IdentityFaulted)]
#[case::other(SubjectReadError::Other, BridgeMintError::IdentityUnresolvable)]
#[tokio::test]
async fn unwraps_refresh_and_revalidates(
    #[case] failure: SubjectReadError,
    #[case] expected: BridgeMintError,
) {
    let RefreshFixture {
        mut prep,
        envelope,
        now,
        identity,
    } = refresh_fixture().await;
    let opened = prep
        .prepare_bridge_refresh("server", Some(envelope.token.expose_secret()), now)
        .await
        .unwrap();
    assert_eq!(opened.ready.identity, identity);
    assert_eq!(opened.upstream_refresh_token.expose_secret(), "upstream");
    assert_eq!(opened.upstream_scope.as_deref(), Some("read"));
    assert_eq!(
        prep.prepare_bridge_refresh("foreign", Some(envelope.token.expose_secret()), now)
            .await
            .unwrap_err(),
        BridgeMintError::InvalidRefresh
    );
    let later = DateTime::from_timestamp(1_780_000_001, 0).unwrap();
    assert_eq!(
        prep.prepare_bridge_refresh("server", Some(envelope.token.expose_secret()), later)
            .await
            .unwrap_err(),
        BridgeMintError::InvalidRefresh
    );
    prep.subjects.store.key = Err(failure);
    assert_eq!(
        prep.prepare_bridge_refresh("server", Some(envelope.token.expose_secret()), now)
            .await
            .unwrap_err(),
        expected
    );
}

struct RefreshFixture {
    prep: BridgePrep<Store, Jwt>,
    envelope: SealedEnvelope,
    now: DateTime<Utc>,
    identity: EnvelopeIdentity,
}
async fn refresh_fixture() -> RefreshFixture {
    let master = SecretString::from("master");
    let derived_keys = Arc::new(DerivedKeys::default());
    let keys = derived_keys.envelope(&master).await.unwrap();
    let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
    let identity = EnvelopeIdentity {
        server_id: "server".to_owned(),
        subject_type: SubjectType::KeyHash,
        subject: "hash".to_owned(),
    };
    let credential = RefreshCredential {
        refresh_token: SecretString::from("upstream"),
        scope: Some("read".to_owned()),
        expires_in: Some(1),
    };
    let envelope =
        mint_refresh_envelope(identity.clone(), credential, &keys, now, &OsNonces).unwrap();
    let prep = BridgePrep {
        subjects: subjects("{}"),
        jwt: jwt(),
        settings: BridgeMintSettings {
            derived_keys,
            master_key: Some(master),
            jwt_client_field_set: false,
        },
    };
    RefreshFixture {
        prep,
        envelope,
        now,
        identity,
    }
}

#[tokio::test]
async fn shared_derivations_cover_mint_and_refresh() {
    let RefreshFixture {
        mut prep,
        envelope,
        now,
        identity,
    } = refresh_fixture().await;
    prep.settings.derived_keys.shutdown().await;
    let minted = prep
        .prepare_bridge_mint(&headers("key"), "server", Some("user"))
        .await
        .unwrap();
    assert_eq!(minted.identity.subject, "user");
    let refreshed = prep
        .prepare_bridge_refresh("server", Some(envelope.token.expose_secret()), now)
        .await
        .unwrap();
    assert_eq!(refreshed.ready.identity, identity);
    prep.settings.master_key = Some(SecretString::from("rotated"));
    assert_eq!(
        prep.prepare_bridge_refresh("server", Some(envelope.token.expose_secret()), now)
            .await
            .unwrap_err(),
        BridgeMintError::NotConfigured
    );
}
